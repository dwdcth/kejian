//! 基于 `fdl_core::editor::core::Core` 的 CPUI 原生富文本块编辑器画布（Painter & Input）。
//!
//! 职责边界：
//! - 渲染标题（H1–H4 + H1/H2 底线）、段落与行内样式（粗/斜/下划线/删除线/行内代码/链接/前背景色）、
//!   无序/有序列表、D13 `@time` 青色工时胶囊与 `已入库` 徽章、可交互待办复选框与 `▶` 计时按钮、
//!   引用块、提示框、等宽代码块（含语言标签）、分割线、带表头着色与活动单元格高亮的表格，以及
//!   `/storage/local/...` 持久化图片（带 32 条 RGBA 内存缓存与缺失占位）；
//! - 左侧 32px 留白绘制 SiYuan 风格 `⋮⋮` 块操作句柄；
//! - 完整支持指针点击/拖拽选区/双击选词、中文 IME `preedit` 内联绘制与候选框光标上报、
//!   斜杠菜单键盘导航、Word 快捷键、`mod-s` 保存请求、图片剪贴板粘贴与 `alt-up`/`alt-down` 块重排；
//! - 所有命中检测矩形与 `set_ime_caret` 坐标均采用画布局部坐标 `(0..rect.w, 0..total_height)`，
//!   在 `paint()` 绘制时统一叠加 `(rect.x, rect.y)` 并严格裁剪到 `rect`。

use std::collections::{HashMap, VecDeque};

use cpui::{
    Color, CursorIcon, Font, FontWeight, Frame, Key, KeyCode, LineCap, LineJoin, Rect, Response,
    Shortcut, Stroke, StrokeStyle, TextDirection, Theme, Ui,
};
use sjgl_notes::fdl_core::editor::core::{ordered_marker, ordered_number, Pos, TITLE};
use sjgl_notes::fdl_core::model::{Block, BlockId, BlockKind, Marks, RichText, Table};
use sjgl_notes::fdl_core::palette;
use sjgl_notes::image_store::storage_rel_from_url;
use sjgl_notes::rich_editor::slash_items;
use sjgl_notes::RichEditorSession;

/// `ui.custom_area` / `App::paint` 共享的富文本画布标签。
pub const NOTE_CANVAS_TAG: u32 = 104;

const GUTTER_W: f32 = 32.0;
const PAD_RIGHT: f32 = 16.0;
const PAD_TOP: f32 = 16.0;
const PAD_BOTTOM: f32 = 24.0;
const INDENT_STEP: f32 = 22.0;
const MIN_CANVAS_H: f32 = 460.0;
const MAX_IMG_CACHE: usize = 32;
const MAX_IMG_HEIGHT: f32 = 320.0;
const MAX_IMG_PIXELS: u64 = 16_000_000;
const MAX_CLIPBOARD_PNG_BYTES: usize = 8 * 1024 * 1024;
const BLOCK_GAP: f32 = 6.0;

/// 画布向宿主视图上报的语义事件（延迟派发，不直接耦合数据库/网络）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CanvasAction {
    StartTaskTimer {
        title: String,
        anchor_id: Option<String>,
    },
    ToggleTodoChanged,
    RequestSave,
    RequestInsertImage,
    PasteClipboardImage {
        png: Vec<u8>,
    },
    OpenBlockMenu {
        block_id: BlockId,
    },
    DocumentEdited,
}

/// 富文本画布运行时状态。
pub struct NoteCanvasState {
    pub session: RichEditorSession,
    pub note_id: Option<sjgl_core::Id>,
    pub dirty: bool,
    pub open_block_menu: Option<BlockId>,
    pub slash_selected_idx: usize,

    last_synced_md: String,
    layout_cache: Option<VisualLayout>,
    layout_key: Option<LayoutKey>,
    layout_dirty: bool,
    total_height: f32,
    preedit: String,
    preedit_cursor: Option<(usize, usize)>,
    caret_rect: Option<Rect>,
    pointer_local: Option<(f32, f32)>,
    hovered_block: Option<BlockId>,
    pointer_down: bool,
    dragging_selection: bool,
    focused: bool,
    desired_x: Option<f32>,
    slash_dismissed_at: Option<(BlockId, usize)>,
    image_cache: ImageCache,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LayoutKey {
    revision: u64,
    width_px: i32,
    dark: bool,
    preedit: String,
    preedit_cursor: Option<(usize, usize)>,
}

struct DecodedImage {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

#[derive(Default)]
struct ImageCache {
    entries: HashMap<String, Option<DecodedImage>>,
    order: VecDeque<String>,
}

impl ImageCache {
    fn get_or_load(&mut self, url: &str) -> Option<(u32, u32)> {
        if let Some(entry) = self.entries.get(url) {
            return entry.as_ref().map(|img| (img.width, img.height));
        }
        let decoded = load_storage_image(url);
        let dims = decoded.as_ref().map(|img| (img.width, img.height));
        while self.order.len() >= MAX_IMG_CACHE {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            }
        }
        self.order.push_back(url.to_string());
        self.entries.insert(url.to_string(), decoded);
        dims
    }

    fn get_cached(&self, url: &str) -> Option<&DecodedImage> {
        self.entries.get(url).and_then(Option::as_ref)
    }
}

fn load_storage_image(url: &str) -> Option<DecodedImage> {
    let rel = storage_rel_from_url(url)?;
    let bytes = sjgl_core::storage::Storage::default()
        .get("local", rel)
        .ok()?;
    let img = image::load_from_memory(&bytes).ok()?;
    let w = img.width();
    let h = img.height();
    if w == 0 || h == 0 || w > 8192 || h > 8192 || u64::from(w) * u64::from(h) > MAX_IMG_PIXELS {
        return None;
    }
    let rgba = img.to_rgba8();
    Some(DecodedImage {
        width: rgba.width(),
        height: rgba.height(),
        rgba: rgba.into_raw(),
    })
}

/// 文本片段及其逐字符精确 X 坐标（画布局部坐标），供无 `Frame` 的 `handle_ui` 精准命中测试。
#[derive(Clone)]
struct StyledSegment {
    byte_start: usize,
    byte_end: usize,
    text: String,
    x: f32,
    w: f32,
    font: Font,
    marks: Marks,
    code_pad: bool,
    /// `(block_byte_offset, local_x)` 递增序列，首项为 `(byte_start, x)`，末项为 `(byte_end, x + w)`。
    stops: Vec<(usize, f32)>,
}

impl StyledSegment {
    fn x_for_offset(&self, off: usize) -> f32 {
        if self.stops.is_empty() {
            return self.x;
        }
        for w in self.stops.windows(2) {
            let (b0, x0) = w[0];
            let (b1, x1) = w[1];
            if off <= b0 {
                return x0;
            }
            if off < b1 {
                let ratio = (off - b0) as f32 / (b1 - b0).max(1) as f32;
                return x0 + (x1 - x0) * ratio;
            }
        }
        self.stops.last().map_or(self.x + self.w, |s| s.1)
    }

    fn offset_for_x(&self, target_x: f32) -> usize {
        if self.stops.is_empty() {
            return self.byte_start;
        }
        if target_x <= self.stops[0].1 {
            return self.stops[0].0;
        }
        for w in self.stops.windows(2) {
            let (b0, x0) = w[0];
            let (b1, x1) = w[1];
            if target_x <= x1 {
                let mid = (x0 + x1) * 0.5;
                return if target_x < mid { b0 } else { b1 };
            }
        }
        self.stops.last().map_or(self.byte_end, |s| s.0)
    }
}

#[derive(Clone)]
struct VisualLine {
    block_id: BlockId,
    y: f32,
    h: f32,
    baseline: f32,
    x: f32,
    byte_start: usize,
    byte_end: usize,
    base_font: Font,
    is_todo_done: bool,
    is_muted: bool,
    is_header: bool,
    segments: Vec<StyledSegment>,
}

impl VisualLine {
    fn x_for_offset(&self, off: usize) -> f32 {
        for seg in &self.segments {
            if off <= seg.byte_end {
                return seg.x_for_offset(off);
            }
        }
        self.segments
            .last()
            .map_or(self.x, |s| s.x + s.w + if s.code_pad { 3.0 } else { 0.0 })
    }

    fn offset_for_x(&self, target_x: f32) -> usize {
        if self.segments.is_empty() {
            return self.byte_start;
        }
        if target_x <= self.segments[0].x {
            return self.segments[0].byte_start;
        }
        for seg in &self.segments {
            let pad = if seg.code_pad { 3.0 } else { 0.0 };
            if target_x <= seg.x + seg.w + pad {
                return seg.offset_for_x(target_x);
            }
        }
        self.segments.last().map_or(self.byte_end, |s| s.byte_end)
    }
}

struct BlockHit {
    block_id: BlockId,
    y: f32,
    h: f32,
    gutter_rect: Rect,
    plain_text: String,
    anchor_id: Option<String>,
    checkbox_rect: Option<Rect>,
    timer_rect: Option<Rect>,
    fallback_offset: usize,
}

struct CellHit {
    rect: Rect,
    table_id: BlockId,
    row: usize,
    col: usize,
    first_block: BlockId,
}

enum DrawDecor {
    HeadingRule {
        x: f32,
        y: f32,
        w: f32,
    },
    BulletDot {
        cx: f32,
        cy: f32,
        r: f32,
    },
    OrderedMarker {
        x: f32,
        baseline: f32,
        text: String,
        font_size: f32,
    },
    Checkbox {
        rect: Rect,
        done: bool,
    },
    TodoBadges {
        anchor_rect: Option<Rect>,
        timer_rect: Rect,
    },
    TimePill {
        rect: Rect,
        label: String,
        anchor_rect: Option<Rect>,
    },
    QuoteBox {
        bg_rect: Rect,
        bar_rect: Rect,
    },
    CalloutCard {
        rect: Rect,
        emoji: String,
        emoji_x: f32,
        emoji_baseline: f32,
        bg_name: Option<String>,
        border_name: Option<String>,
    },
    CodeCard {
        rect: Rect,
        lang: String,
    },
    Divider {
        x: f32,
        y: f32,
        w: f32,
    },
    TableBg {
        outer_rect: Rect,
        header_rects: Vec<Rect>,
        cell_rects: Vec<Rect>,
    },
    ImageItem {
        box_rect: Rect,
        img_rect: Option<Rect>,
        url: String,
        caption: Option<String>,
        caption_x: f32,
        caption_baseline: f32,
    },
    PlaceholderCard {
        rect: Rect,
        label: String,
    },
}

struct VisualLayout {
    width: f32,
    total_height: f32,
    blocks: Vec<BlockHit>,
    lines: Vec<VisualLine>,
    decors: Vec<DrawDecor>,
    cells: Vec<CellHit>,
    show_empty_placeholder: bool,
    placeholder_pos: (f32, f32),
}

impl VisualLayout {
    fn hit_block_at(&self, px: f32, py: f32) -> Option<&BlockHit> {
        self.blocks
            .iter()
            .rev()
            .find(|b| py >= b.y && py < b.y + b.h && px >= 0.0 && px <= self.width)
    }

    fn hit_pos(&self, px: f32, py: f32) -> Option<Pos> {
        // 1. 优先命中具体视觉行
        if let Some(line) = self.lines.iter().find(|l| py >= l.y && py < l.y + l.h) {
            return Some(Pos::new(line.block_id, line.offset_for_x(px)));
        }
        // 2. 其次命中表格单元格空白区
        if let Some(cell) = self.cells.iter().find(|c| c.rect.contains(px, py)) {
            let cell_lines: Vec<_> = self
                .lines
                .iter()
                .filter(|l| l.block_id == cell.first_block)
                .collect();
            if let Some(closest) = cell_lines.into_iter().min_by(|a, b| {
                let da = (py - (a.y + a.h * 0.5)).abs();
                let db = (py - (b.y + b.h * 0.5)).abs();
                da.total_cmp(&db)
            }) {
                return Some(Pos::new(closest.block_id, closest.offset_for_x(px)));
            }
            return Some(Pos::new(cell.first_block, 0));
        }
        // 3. 命中块带空白处（如 @time 胶囊区或行间距）
        if let Some(b) = self.hit_block_at(px, py) {
            let block_lines: Vec<_> = self
                .lines
                .iter()
                .filter(|l| l.block_id == b.block_id)
                .collect();
            if let Some(closest) = block_lines.into_iter().min_by(|a, b| {
                let da = (py - (a.y + a.h * 0.5)).abs();
                let db = (py - (b.y + b.h * 0.5)).abs();
                da.total_cmp(&db)
            }) {
                return Some(Pos::new(closest.block_id, closest.offset_for_x(px)));
            }
            if let Some(line) = self.lines.iter().find(|l| l.y >= b.y && l.y < b.y + b.h) {
                return Some(Pos::new(line.block_id, line.offset_for_x(px)));
            }
            return Some(Pos::new(b.block_id, b.fallback_offset));
        }
        // 4. 越界回落到首行或末行
        if self.lines.is_empty() {
            return None;
        }
        if py < self.lines[0].y {
            let first = &self.lines[0];
            return Some(Pos::new(first.block_id, first.byte_start));
        }
        let last = self.lines.last()?;
        Some(Pos::new(last.block_id, last.offset_for_x(px)))
    }

    fn line_index_for_pos(&self, pos: Pos) -> Option<usize> {
        let mut fallback = None;
        for (i, line) in self.lines.iter().enumerate() {
            if line.block_id != pos.block {
                continue;
            }
            if pos.offset >= line.byte_start && pos.offset <= line.byte_end {
                return Some(i);
            }
            fallback = Some(i);
        }
        fallback
    }
}

impl NoteCanvasState {
    pub fn new_from_markdown(note_id: Option<sjgl_core::Id>, title: &str, md: &str) -> Self {
        Self {
            session: RichEditorSession::from_markdown(md, title),
            note_id,
            dirty: false,
            open_block_menu: None,
            slash_selected_idx: 0,
            last_synced_md: md.to_string(),
            layout_cache: None,
            layout_key: None,
            layout_dirty: true,
            total_height: MIN_CANVAS_H,
            preedit: String::new(),
            preedit_cursor: None,
            caret_rect: None,
            pointer_local: None,
            hovered_block: None,
            pointer_down: false,
            dragging_selection: false,
            focused: false,
            desired_x: None,
            slash_dismissed_at: None,
            image_cache: ImageCache::default(),
        }
    }

    pub fn sync_from_markdown(&mut self, note_id: Option<sjgl_core::Id>, title: &str, md: &str) {
        let switched_note = self.note_id != note_id;
        let external_update = !self.dirty && self.last_synced_md != md;
        if !switched_note && !external_update {
            return;
        }
        self.session = RichEditorSession::from_markdown(md, title);
        self.note_id = note_id;
        self.dirty = false;
        self.last_synced_md = md.to_string();
        self.open_block_menu = None;
        self.slash_selected_idx = 0;
        self.slash_dismissed_at = None;
        self.preedit.clear();
        self.preedit_cursor = None;
        self.caret_rect = None;
        self.desired_x = None;
        self.pointer_down = false;
        self.dragging_selection = false;
        if switched_note {
            self.total_height = MIN_CANVAS_H;
        }
        self.invalidate_layout();
    }

    pub fn to_markdown(&self) -> String {
        self.session.to_markdown()
    }

    pub fn content_height(&self) -> f32 {
        self.total_height.max(MIN_CANVAS_H)
    }

    pub fn has_text_selection(&self) -> bool {
        self.session.has_selection()
    }

    pub fn insert_uploaded_image(&mut self, url: &str, caption: Option<&str>) {
        self.session.insert_image(url, caption);
        self.dirty = true;
        self.invalidate_layout();
    }

    pub fn invalidate_layout(&mut self) {
        self.layout_dirty = true;
        self.layout_key = None;
    }

    pub fn handle_ui(&mut self, ui: &mut Ui<'_>, resp: &Response) -> Vec<CanvasAction> {
        let mut actions = Vec::new();
        self.focused = resp.focused();

        let rect = resp.rect();
        let local_ptr = ui.pointer().map(|(mx, my)| (mx - rect.x, my - rect.y));
        self.pointer_local = if resp.hovered() || resp.pressed() {
            local_ptr
        } else {
            None
        };

        // 悬停块与指针形状
        let mut hover_interactive = false;
        if resp.hovered()
            && let Some((px, py)) = local_ptr
            && let Some(layout) = &self.layout_cache
        {
            self.hovered_block = layout.hit_block_at(px, py).map(|b| b.block_id);
            hover_interactive = layout.blocks.iter().any(|b| {
                b.gutter_rect.contains(px, py)
                    || b.checkbox_rect.is_some_and(|r| r.contains(px, py))
                    || b.timer_rect.is_some_and(|r| r.contains(px, py))
            });
            ui.set_cursor(if hover_interactive {
                CursorIcon::Pointer
            } else {
                CursorIcon::Text
            });
        } else if !resp.pressed() {
            self.hovered_block = None;
        }

        // 1. 指针点击与拖拽选区（优先级：句柄 -> 复选框 -> D13 计时按钮 -> 文本/单元格）
        if resp.pressed() {
            if !self.pointer_down {
                self.pointer_down = true;
                self.dragging_selection = false;
                self.desired_x = None;
                if let Some((px, py)) = local_ptr {
                    self.handle_pointer_press(px, py, &mut actions);
                }
            } else if self.dragging_selection
                && let Some((px, py)) = local_ptr
                && let Some(pos) = self.layout_cache.as_ref().and_then(|l| l.hit_pos(px, py))
            {
                self.session.extend_selection_to(pos);
            }
        } else {
            self.pointer_down = false;
            self.dragging_selection = false;
        }

        // 2. 双击选词
        if resp.double_clicked()
            && !hover_interactive
            && let Some((px, py)) = local_ptr
            && let Some(pos) = self.layout_cache.as_ref().and_then(|l| l.hit_pos(px, py))
        {
            self.desired_x = None;
            self.session.select_word_at(pos);
        }

        // 3. 右键打开块菜单
        if resp.secondary_clicked()
            && let Some((px, py)) = local_ptr
            && let Some(bid) = self
                .layout_cache
                .as_ref()
                .and_then(|l| l.hit_block_at(px, py))
                .map(|b| b.block_id)
        {
            self.open_block_menu = Some(bid);
            actions.push(CanvasAction::OpenBlockMenu { block_id: bid });
        }

        // 4. IME 输入、预编辑与图片粘贴
        let ime_snapshot = ui.ime_on(resp).map(|ime| {
            (
                ime.text().to_string(),
                ime.pasted(),
                ime.preedit().to_string(),
                ime.preedit_cursor().map(|r| (r.start, r.end)),
            )
        });
        if let Some((text, pasted, preedit, preedit_cursor)) = ime_snapshot {
            if self.preedit != preedit || self.preedit_cursor != preedit_cursor {
                self.preedit = preedit;
                self.preedit_cursor = preedit_cursor;
                self.invalidate_layout();
            }
            if pasted {
                if let Some(img) = ui.clipboard_image()
                    && img.png().len() <= MAX_CLIPBOARD_PNG_BYTES
                {
                    actions.push(CanvasAction::PasteClipboardImage {
                        png: img.into_png(),
                    });
                } else if !text.is_empty() {
                    self.desired_x = None;
                    self.session.paste_text(&text);
                    self.dirty = true;
                    self.slash_selected_idx = 0;
                    actions.push(CanvasAction::DocumentEdited);
                }
            } else if !text.is_empty() {
                self.desired_x = None;
                self.session.insert_text(&text);
                self.dirty = true;
                self.slash_selected_idx = 0;
                actions.push(CanvasAction::DocumentEdited);
            }
            if let Some(caret) = self.caret_rect {
                ui.set_ime_caret(resp, caret);
            }
        } else if !self.preedit.is_empty() || self.preedit_cursor.is_some() {
            self.preedit.clear();
            self.preedit_cursor = None;
            self.invalidate_layout();
        }

        // 5. 键盘快捷键与编辑命令（仅聚焦时处理）
        if resp.focused() {
            self.handle_keyboard(ui, resp, &mut actions);
        }

        // 若斜杠上下文变化或消失，清理 Esc 忽略记录并收拢索引
        match self.session.slash_query() {
            Some((bid, slash_at, q)) => {
                if self.slash_dismissed_at.is_some_and(|d| d != (bid, slash_at)) {
                    self.slash_dismissed_at = None;
                }
                let count = slash_items(&q).len();
                if count == 0 {
                    self.slash_selected_idx = 0;
                } else if self.slash_selected_idx >= count {
                    self.slash_selected_idx = count - 1;
                }
            }
            None => {
                self.slash_dismissed_at = None;
                self.slash_selected_idx = 0;
            }
        }

        actions
    }

    fn handle_pointer_press(&mut self, px: f32, py: f32, actions: &mut Vec<CanvasAction>) {
        enum HitAction {
            Gutter(BlockId),
            Checkbox(BlockId),
            Timer {
                title: String,
                anchor_id: Option<String>,
            },
            Caret(Pos),
            None,
        }

        let hit = if let Some(layout) = &self.layout_cache {
            if let Some(b) = layout
                .blocks
                .iter()
                .rev()
                .find(|b| b.gutter_rect.contains(px, py))
            {
                HitAction::Gutter(b.block_id)
            } else if let Some(b) = layout
                .blocks
                .iter()
                .rev()
                .find(|b| b.checkbox_rect.is_some_and(|r| r.contains(px, py)))
            {
                HitAction::Checkbox(b.block_id)
            } else if let Some(b) = layout
                .blocks
                .iter()
                .rev()
                .find(|b| b.timer_rect.is_some_and(|r| r.contains(px, py)))
            {
                HitAction::Timer {
                    title: b.plain_text.trim().to_string(),
                    anchor_id: b.anchor_id.clone(),
                }
            } else if let Some(pos) = layout.hit_pos(px, py) {
                HitAction::Caret(pos)
            } else {
                HitAction::None
            }
        } else {
            HitAction::None
        };

        match hit {
            HitAction::Gutter(block_id) => {
                if self.open_block_menu == Some(block_id) {
                    self.open_block_menu = None;
                } else {
                    self.open_block_menu = Some(block_id);
                    actions.push(CanvasAction::OpenBlockMenu { block_id });
                }
            }
            HitAction::Checkbox(block_id) => {
                self.open_block_menu = None;
                self.session.toggle_todo(block_id);
                self.dirty = true;
                actions.push(CanvasAction::ToggleTodoChanged);
                actions.push(CanvasAction::DocumentEdited);
            }
            HitAction::Timer { title, anchor_id } => {
                self.open_block_menu = None;
                actions.push(CanvasAction::StartTaskTimer { title, anchor_id });
            }
            HitAction::Caret(pos) => {
                self.open_block_menu = None;
                self.session.set_caret(pos);
                self.dragging_selection = true;
            }
            HitAction::None => {
                self.open_block_menu = None;
            }
        }
    }

    fn handle_keyboard(
        &mut self,
        ui: &mut Ui<'_>,
        resp: &Response,
        actions: &mut Vec<CanvasAction>,
    ) {
        let shortcuts: Vec<Shortcut> = ui.input().shortcuts.clone();
        let shift_held = ui.input().shift;
        let command_held = ui.input().command;
        let alt_held = shortcuts.iter().any(|s| s.mods.alt);

        let alt_up = has_shortcut(&shortcuts, Shortcut::new(Key::Up).alt());
        let alt_down = has_shortcut(&shortcuts, Shortcut::new(Key::Down).alt());

        let mut consumed_up = false;
        let mut consumed_down = false;
        let mut consumed_enter = false;
        let mut consumed_escape = false;

        // 斜杠菜单键盘导航（仅在未按 Esc 暂时关闭时截获 Up/Down/Enter/Escape）
        if let Some((bid, slash_at, query)) = self.session.slash_query()
            && self.slash_dismissed_at != Some((bid, slash_at))
        {
            let items = slash_items(&query);
            if ui.key_pressed_on(resp, Key::Escape) {
                ui.take_key(Key::Escape);
                self.slash_dismissed_at = Some((bid, slash_at));
                consumed_escape = true;
            } else if !items.is_empty() {
                if !alt_up && ui.key_pressed_on(resp, Key::Up) {
                    self.slash_selected_idx = if self.slash_selected_idx == 0 {
                        items.len() - 1
                    } else {
                        self.slash_selected_idx - 1
                    };
                    consumed_up = true;
                } else if !alt_down && ui.key_pressed_on(resp, Key::Down) {
                    self.slash_selected_idx = (self.slash_selected_idx + 1) % items.len();
                    consumed_down = true;
                } else if ui.key_pressed_on(resp, Key::Enter) {
                    let idx = self.slash_selected_idx.min(items.len() - 1);
                    let cmd = items[idx].cmd;
                    let needs_image = self.session.apply_slash_command(cmd);
                    self.dirty = true;
                    self.slash_selected_idx = 0;
                    self.desired_x = None;
                    actions.push(CanvasAction::DocumentEdited);
                    if needs_image {
                        actions.push(CanvasAction::RequestInsertImage);
                    }
                    consumed_enter = true;
                }
            }
        }

        // 若块菜单处于打开态，优先用 Escape 收起它
        if !consumed_escape && self.open_block_menu.is_some() && ui.key_pressed_on(resp, Key::Escape)
        {
            ui.take_key(Key::Escape);
            self.open_block_menu = None;
        }

        // 富文本 / Word 快捷键（直接读取 input.shortcuts，避免被 KeySet::EDITING 吞掉）
        if has_shortcut(&shortcuts, Shortcut::command('s')) {
            actions.push(CanvasAction::RequestSave);
        }
        if has_shortcut(&shortcuts, Shortcut::command('b')) {
            self.session.toggle_bold();
            self.dirty = true;
            actions.push(CanvasAction::DocumentEdited);
        }
        if has_shortcut(&shortcuts, Shortcut::command('i')) {
            self.session.toggle_italic();
            self.dirty = true;
            actions.push(CanvasAction::DocumentEdited);
        }
        if has_shortcut(&shortcuts, Shortcut::command('u')) {
            self.session.toggle_underline();
            self.dirty = true;
            actions.push(CanvasAction::DocumentEdited);
        }
        if has_shortcut(&shortcuts, Shortcut::command('s').shift()) {
            self.session.toggle_strike();
            self.dirty = true;
            actions.push(CanvasAction::DocumentEdited);
        }
        if has_shortcut(&shortcuts, Shortcut::command('e')) {
            self.session.toggle_code();
            self.dirty = true;
            actions.push(CanvasAction::DocumentEdited);
        }
        if alt_up {
            let cur = self.session.current_block_id();
            if self.session.move_block_up(cur) {
                self.dirty = true;
                self.desired_x = None;
                actions.push(CanvasAction::DocumentEdited);
            }
            consumed_up = true;
        }
        if alt_down {
            let cur = self.session.current_block_id();
            if self.session.move_block_down(cur) {
                self.dirty = true;
                self.desired_x = None;
                actions.push(CanvasAction::DocumentEdited);
            }
            consumed_down = true;
        }

        // 选区 / 剪贴板 / 撤销重做
        if ui.key_pressed_on(resp, Key::SelectAll) {
            self.session.select_all();
        }
        if ui.key_pressed_on(resp, Key::Copy)
            && let Some(text) = self.session.copy_selection()
        {
            ui.copy_text(text);
        }
        if ui.key_pressed_on(resp, Key::Cut)
            && let Some(text) = self.session.cut_selection()
        {
            ui.copy_text(text);
            self.dirty = true;
            self.desired_x = None;
            actions.push(CanvasAction::DocumentEdited);
        }
        if ui.key_pressed_on(resp, Key::Undo) && self.session.undo() {
            self.dirty = true;
            self.desired_x = None;
            actions.push(CanvasAction::DocumentEdited);
        }
        if ui.key_pressed_on(resp, Key::Redo) && self.session.redo() {
            self.dirty = true;
            self.desired_x = None;
            actions.push(CanvasAction::DocumentEdited);
        }

        // 结构与文本编辑键
        if !consumed_enter && ui.key_pressed_on(resp, Key::Enter) {
            self.session.enter();
            self.dirty = true;
            self.desired_x = None;
            actions.push(CanvasAction::DocumentEdited);
        }
        if ui.key_pressed_on(resp, Key::Backspace) {
            let word_back = command_held
                || alt_held
                || shortcuts.iter().any(|s| {
                    s.key == KeyCode::Named(Key::Backspace)
                        && (s.mods.ctrl || s.mods.cmd || s.mods.alt)
                });
            if word_back {
                self.session.delete_word_back();
            } else {
                self.session.backspace();
            }
            self.dirty = true;
            self.desired_x = None;
            actions.push(CanvasAction::DocumentEdited);
        }
        if ui.key_pressed_on(resp, Key::Delete) {
            self.session.delete_forward();
            self.dirty = true;
            self.desired_x = None;
            actions.push(CanvasAction::DocumentEdited);
        }
        if ui.key_pressed_on(resp, Key::Tab) {
            let outdent = shift_held || has_shift_for(&shortcuts, Key::Tab);
            ui.take_key(Key::Tab);
            if outdent {
                self.session.outdent();
            } else {
                self.session.indent();
            }
            self.dirty = true;
            self.desired_x = None;
            actions.push(CanvasAction::DocumentEdited);
        }

        // 光标移动与 Shift 扩展选区
        if ui.key_pressed_on(resp, Key::WordLeft) {
            let ext = shift_held || has_shift_for(&shortcuts, Key::Left);
            self.desired_x = None;
            self.session.move_word_left(ext);
        } else if ui.key_pressed_on(resp, Key::Left) {
            let ext = shift_held || has_shift_for(&shortcuts, Key::Left);
            self.desired_x = None;
            self.session.move_caret_left(ext);
        }

        if ui.key_pressed_on(resp, Key::WordRight) {
            let ext = shift_held || has_shift_for(&shortcuts, Key::Right);
            self.desired_x = None;
            self.session.move_word_right(ext);
        } else if ui.key_pressed_on(resp, Key::Right) {
            let ext = shift_held || has_shift_for(&shortcuts, Key::Right);
            self.desired_x = None;
            self.session.move_caret_right(ext);
        }

        if ui.key_pressed_on(resp, Key::Home) {
            let ext = shift_held
                || has_shift_for(&shortcuts, Key::Home)
                || has_shift_for(&shortcuts, Key::Left);
            self.desired_x = None;
            self.session.move_home(ext);
        }
        if ui.key_pressed_on(resp, Key::End) {
            let ext = shift_held
                || has_shift_for(&shortcuts, Key::End)
                || has_shift_for(&shortcuts, Key::Right);
            self.desired_x = None;
            self.session.move_end(ext);
        }

        if !consumed_up && ui.key_pressed_on(resp, Key::Up) {
            let ext = shift_held || has_shift_for(&shortcuts, Key::Up);
            self.move_caret_vertical(-1, ext);
        }
        if !consumed_down && ui.key_pressed_on(resp, Key::Down) {
            let ext = shift_held || has_shift_for(&shortcuts, Key::Down);
            self.move_caret_vertical(1, ext);
        }
    }

    fn move_caret_vertical(&mut self, dir: i32, extend: bool) {
        let head = self.session.core().sel.head;
        let next_pos = if let Some(layout) = &self.layout_cache
            && let Some(line_idx) = layout.line_index_for_pos(head)
        {
            let cur_line = &layout.lines[line_idx];
            let target_x = self
                .desired_x
                .unwrap_or_else(|| cur_line.x_for_offset(head.offset));
            self.desired_x = Some(target_x);
            let target_idx = if dir < 0 {
                line_idx.checked_sub(1)
            } else {
                (line_idx + 1 < layout.lines.len()).then_some(line_idx + 1)
            };
            target_idx.map(|i| {
                let target_line = &layout.lines[i];
                Pos::new(target_line.block_id, target_line.offset_for_x(target_x))
            })
        } else {
            None
        };

        if let Some(pos) = next_pos {
            if extend {
                self.session.extend_selection_to(pos);
            } else {
                self.session.set_caret(pos);
            }
            return;
        }

        // 无布局缓存或已达首/末行时退化到块级单位导航
        let units: Vec<_> = self
            .session
            .core()
            .units()
            .into_iter()
            .filter(|u| u.id != TITLE)
            .collect();
        let Some(idx) = units.iter().position(|u| u.id == head.block) else {
            return;
        };
        let next_unit = if dir < 0 {
            idx.checked_sub(1).map(|i| units[i])
        } else {
            units.get(idx + 1).copied()
        };
        if let Some(u) = next_unit {
            let pos = if dir < 0 && u.text {
                Pos::new(u.id, self.session.core().len_of(u.id))
            } else {
                Pos::new(u.id, 0)
            };
            if extend {
                self.session.extend_selection_to(pos);
            } else {
                self.session.set_caret(pos);
            }
        }
    }

    pub fn paint(&mut self, frame: &mut Frame<'_>, rect: Rect, theme: &Theme, dark: bool) {
        if rect.w <= 1.0 || rect.h <= 1.0 {
            return;
        }

        let key = LayoutKey {
            revision: self.session.revision(),
            width_px: rect.w.round() as i32,
            dark,
            preedit: self.preedit.clone(),
            preedit_cursor: self.preedit_cursor,
        };

        if self.layout_dirty || self.layout_key.as_ref() != Some(&key) || self.layout_cache.is_none()
        {
            let layout = {
                let Self {
                    session,
                    image_cache,
                    ..
                } = self;
                build_layout(frame, rect.w, session, image_cache)
            };
            self.total_height = layout.total_height;
            self.layout_cache = Some(layout);
            self.layout_key = Some(key);
            self.layout_dirty = false;
        }

        let ox = rect.x;
        let oy = rect.y;
        let canvas_bg = theme.surface;
        let sel_color = theme.accent.alpha(if dark { 0.34 } else { 0.22 });
        let head = self.session.core().sel.head;
        let has_range_sel = !self.session.core().sel.is_collapsed();
        let active_cell = self.session.core().cell_of(head.block);
        let units = self.session.core().units();

        let mut computed_caret: Option<Rect> = None;

        frame.within(rect, |frame| {
            // 1. 底层画布背景
            frame.rect(rect, canvas_bg);

            let Some(layout) = &self.layout_cache else {
                return;
            };

            // 2. 装饰容器层（引用/提示框/代码块/表格底色/分割线/标题底线）
            for decor in &layout.decors {
                match decor {
                    DrawDecor::QuoteBox { bg_rect, bar_rect } => {
                        let bg = Rect::new(ox + bg_rect.x, oy + bg_rect.y, bg_rect.w, bg_rect.h);
                        let bar =
                            Rect::new(ox + bar_rect.x, oy + bar_rect.y, bar_rect.w, bar_rect.h);
                        frame.rounded(bg, 6.0, theme.muted.alpha(if dark { 0.55 } else { 0.65 }));
                        frame.rounded(bar, 1.5, theme.accent.alpha(0.65));
                    }
                    DrawDecor::CalloutCard {
                        rect: cr,
                        bg_name,
                        border_name,
                        ..
                    } => {
                        let r = Rect::new(ox + cr.x, oy + cr.y, cr.w, cr.h);
                        let fill = bg_name
                            .as_deref()
                            .and_then(|n| map_block_bg(n, dark))
                            .unwrap_or_else(|| theme.accent.alpha(if dark { 0.14 } else { 0.08 }));
                        let stroke = border_name
                            .as_deref()
                            .and_then(|n| map_text_color(n, dark))
                            .unwrap_or_else(|| theme.accent.alpha(if dark { 0.35 } else { 0.25 }));
                        frame.rounded(r, 8.0, fill);
                        frame.stroke_rounded(r, 8.0, StrokeStyle::new(1.0), stroke, rect);
                    }
                    DrawDecor::CodeCard { rect: cr, .. } => {
                        let r = Rect::new(ox + cr.x, oy + cr.y, cr.w, cr.h);
                        let bg = if dark {
                            Color::hex(0x0F131B)
                        } else {
                            theme.muted
                        };
                        frame.rounded(r, 8.0, bg);
                        frame.stroke_rounded(r, 8.0, StrokeStyle::new(1.0), theme.border, rect);
                    }
                    DrawDecor::TableBg {
                        outer_rect,
                        header_rects,
                        cell_rects,
                    } => {
                        let outer = Rect::new(
                            ox + outer_rect.x,
                            oy + outer_rect.y,
                            outer_rect.w,
                            outer_rect.h,
                        );
                        frame.rounded(outer, 6.0, theme.surface);
                        let hdr_bg = if dark {
                            Color::hex(0x1F2736)
                        } else {
                            theme.muted
                        };
                        for hr in header_rects {
                            frame.rect(Rect::new(ox + hr.x, oy + hr.y, hr.w, hr.h), hdr_bg);
                        }
                        for cr in cell_rects {
                            frame.stroke_rounded(
                                Rect::new(ox + cr.x, oy + cr.y, cr.w, cr.h),
                                0.0,
                                StrokeStyle::new(1.0),
                                theme.border,
                                rect,
                            );
                        }
                        frame.stroke_rounded(outer, 6.0, StrokeStyle::new(1.0), theme.border, rect);
                    }
                    DrawDecor::HeadingRule { x, y, w } => {
                        frame.rect(
                            Rect::new(ox + x, oy + y, *w, 1.0),
                            theme.border.alpha(if dark { 0.7 } else { 0.85 }),
                        );
                    }
                    DrawDecor::Divider { x, y, w } => {
                        frame.rect(Rect::new(ox + x, oy + y, *w, 1.0), theme.border);
                    }
                    DrawDecor::PlaceholderCard { rect: pr, label } => {
                        let r = Rect::new(ox + pr.x, oy + pr.y, pr.w, pr.h);
                        frame.rounded(r, 8.0, theme.muted.alpha(0.65));
                        frame.stroke_rounded(r, 8.0, StrokeStyle::new(1.0), theme.border, rect);
                        let font = Font::ui(12.5);
                        let m = frame.metrics(font);
                        let base = r.y + (r.h - m.ascent - m.descent) * 0.5 + m.ascent;
                        frame.text_line(
                            font,
                            (r.x + 12.0, base),
                            label,
                            TextDirection::Ltr,
                            theme.muted_foreground,
                            rect,
                        );
                    }
                    _ => {}
                }
            }

            // 活动表格单元格强调边框
            if let Some((tid, ar, ac)) = active_cell {
                for cell in &layout.cells {
                    if cell.table_id == tid && cell.row == ar && cell.col == ac {
                        let cr = Rect::new(
                            ox + cell.rect.x,
                            oy + cell.rect.y,
                            cell.rect.w,
                            cell.rect.h,
                        );
                        frame.stroke_rounded(cr, 0.0, StrokeStyle::new(1.5), theme.accent, rect);
                    }
                }
            }

            // 3. 选区高亮矩形层
            if has_range_sel {
                for line in &layout.lines {
                    if let Some(sel_range) = self.session.core().range_in(line.block_id, &units) {
                        let s = sel_range.start.max(line.byte_start);
                        let e = sel_range.end.min(line.byte_end);
                        if s < e || (sel_range.start < line.byte_start && sel_range.end > line.byte_end)
                        {
                            let x0 = line.x_for_offset(s);
                            let x1 = line.x_for_offset(e);
                            frame.rounded(
                                Rect::new(ox + x0, oy + line.y + 1.0, (x1 - x0).max(5.0), line.h - 2.0),
                                2.0,
                                sel_color,
                            );
                        }
                    }
                }
            }

            // 4. 列表符号、复选框、胶囊、代码块语言标签、提示框 emoji、图片
            for decor in &layout.decors {
                match decor {
                    DrawDecor::BulletDot { cx, cy, r } => {
                        frame.rounded(
                            Rect::new(ox + cx - r, oy + cy - r, r * 2.0, r * 2.0),
                            *r,
                            theme.muted_foreground,
                        );
                    }
                    DrawDecor::OrderedMarker {
                        x,
                        baseline,
                        text,
                        font_size,
                    } => {
                        frame.text_line(
                            Font::ui(*font_size).weight(FontWeight::MEDIUM),
                            (ox + x, oy + baseline),
                            text,
                            TextDirection::Ltr,
                            theme.muted_foreground,
                            rect,
                        );
                    }
                    DrawDecor::Checkbox { rect: cb, done } => {
                        let r = Rect::new(ox + cb.x, oy + cb.y, cb.w, cb.h);
                        if *done {
                            frame.rounded(r, 4.0, theme.accent);
                            let strokes = [
                                Stroke::Line(r.x + 3.5, r.y + r.h * 0.52, r.x + r.w * 0.43, r.y + r.h - 4.0),
                                Stroke::Line(r.x + r.w * 0.43, r.y + r.h - 4.0, r.x + r.w - 3.2, r.y + 4.2),
                            ];
                            frame.stroke(&strokes, 1.8, theme.accent_foreground, rect);
                        } else {
                            frame.rounded(r, 4.0, theme.surface);
                            frame.stroke_rounded(
                                r,
                                4.0,
                                StrokeStyle::new(1.5),
                                theme.border_strong,
                                rect,
                            );
                        }
                    }
                    DrawDecor::TodoBadges {
                        anchor_rect,
                        timer_rect,
                    } => {
                        if let Some(ar) = anchor_rect {
                            let r = Rect::new(ox + ar.x, oy + ar.y, ar.w, ar.h);
                            draw_pill(
                                frame,
                                r,
                                "已联动",
                                theme.success.alpha(if dark { 0.22 } else { 0.12 }),
                                theme.success.alpha(0.32),
                                theme.success,
                                rect,
                            );
                        }
                        let tr = Rect::new(
                            ox + timer_rect.x,
                            oy + timer_rect.y,
                            timer_rect.w,
                            timer_rect.h,
                        );
                        let hovered = self
                            .pointer_local
                            .is_some_and(|(px, py)| timer_rect.contains(px, py));
                        draw_pill(
                            frame,
                            tr,
                            "▶",
                            theme.accent.alpha(if hovered {
                                if dark { 0.34 } else { 0.20 }
                            } else if dark {
                                0.20
                            } else {
                                0.10
                            }),
                            theme.accent.alpha(0.38),
                            theme.accent,
                            rect,
                        );
                    }
                    DrawDecor::TimePill {
                        rect: pr,
                        label,
                        anchor_rect,
                    } => {
                        let teal = if dark {
                            Color::hex(0x5EEAD4)
                        } else {
                            Color::hex(0x0F766E)
                        };
                        let r = Rect::new(ox + pr.x, oy + pr.y, pr.w, pr.h);
                        draw_pill(
                            frame,
                            r,
                            label,
                            Color::hex(0x0D9488).alpha(if dark { 0.25 } else { 0.13 }),
                            Color::hex(0x0D9488).alpha(0.40),
                            teal,
                            rect,
                        );
                        if let Some(ar) = anchor_rect {
                            let ar_win = Rect::new(ox + ar.x, oy + ar.y, ar.w, ar.h);
                            draw_pill(
                                frame,
                                ar_win,
                                "已入库",
                                theme.success.alpha(if dark { 0.22 } else { 0.12 }),
                                theme.success.alpha(0.32),
                                theme.success,
                                rect,
                            );
                        }
                    }
                    DrawDecor::CalloutCard {
                        emoji,
                        emoji_x,
                        emoji_baseline,
                        ..
                    } => {
                        frame.text_line(
                            Font::ui(15.0),
                            (ox + emoji_x, oy + emoji_baseline),
                            emoji,
                            TextDirection::Ltr,
                            theme.foreground,
                            rect,
                        );
                    }
                    DrawDecor::CodeCard { rect: cr, lang } if !lang.is_empty() => {
                        let font = Font::mono(11.0);
                        let lw = frame.measure_line(font, lang, TextDirection::Ltr);
                        let m = frame.metrics(font);
                        let badge_w = lw + 12.0;
                        let badge_r = Rect::new(ox + cr.right() - badge_w - 8.0, oy + cr.y + 6.0, badge_w, 18.0);
                        frame.rounded(badge_r, 4.0, theme.surface.alpha(if dark { 0.65 } else { 0.85 }));
                        frame.stroke_rounded(badge_r, 4.0, StrokeStyle::new(1.0), theme.border, rect);
                        let base = badge_r.y + (badge_r.h - m.ascent - m.descent) * 0.5 + m.ascent;
                        frame.text_line(
                            font,
                            (badge_r.x + 6.0, base),
                            lang,
                            TextDirection::Ltr,
                            theme.muted_foreground,
                            rect,
                        );
                    }
                    DrawDecor::ImageItem {
                        box_rect,
                        img_rect,
                        url,
                        caption,
                        caption_x,
                        caption_baseline,
                    } => {
                        if let Some(ir) = img_rect
                            && let Some(decoded) = self.image_cache.get_cached(url)
                        {
                            let dr = Rect::new(ox + ir.x, oy + ir.y, ir.w, ir.h);
                            frame.pixels_scaled(dr, decoded.width, decoded.height, &decoded.rgba, rect);
                            frame.round_corners(dr, 6.0, canvas_bg);
                            frame.stroke_rounded(dr, 6.0, StrokeStyle::new(1.0), theme.border, rect);
                        } else {
                            let r = Rect::new(ox + box_rect.x, oy + box_rect.y, box_rect.w, box_rect.h);
                            frame.rounded(r, 8.0, theme.muted.alpha(if dark { 0.6 } else { 0.85 }));
                            let dashes = [5.0, 4.0];
                            frame.stroke_rounded(
                                r,
                                8.0,
                                StrokeStyle::new(1.0).dash(&dashes, 0.0),
                                theme.border_strong,
                                rect,
                            );
                            let font = Font::ui(12.5);
                            let m = frame.metrics(font);
                            let label = format!("图片未找到：{}", short_image_name(url));
                            let tw = frame.measure_line(font, &label, TextDirection::Ltr);
                            let tx = r.x + ((r.w - tw) * 0.5).max(12.0);
                            let ty = r.y + (r.h - m.ascent - m.descent) * 0.5 + m.ascent;
                            frame.text_line(
                                font,
                                (tx, ty),
                                &label,
                                TextDirection::Ltr,
                                theme.muted_foreground,
                                rect,
                            );
                        }
                        if let Some(cap) = caption
                            && !cap.is_empty()
                        {
                            frame.text_line(
                                Font::ui(12.0),
                                (ox + caption_x, oy + caption_baseline),
                                cap,
                                TextDirection::Ltr,
                                theme.muted_foreground,
                                rect,
                            );
                        }
                    }
                    _ => {}
                }
            }

            // 5. 空文档占位提示
            if layout.show_empty_placeholder && self.preedit.is_empty() {
                let (px, base) = layout.placeholder_pos;
                frame.text_line(
                    Font::ui(14.0),
                    (ox + px, oy + base),
                    "输入正文，或输入 / 呼出块菜单…",
                    TextDirection::Ltr,
                    theme.muted_foreground.alpha(0.75),
                    rect,
                );
            }

            // 6. 正文与行内样式片段
            let inline_code_bg = if dark {
                Color::hex(0x2A3446)
            } else {
                Color::hex(0xEEF1F6)
            };
            let inline_code_fg = if dark {
                Color::hex(0xF87171)
            } else {
                Color::hex(0xC0392B)
            };

            for line in &layout.lines {
                for seg in &line.segments {
                    let sx = ox + seg.x;
                    let sy = oy + line.baseline;
                    let draw_w = seg.w;

                    if let Some(ref bg_name) = seg.marks.bg_color
                        && let Some(bg_col) = map_inline_bg(&bg_name.0, dark)
                    {
                        frame.rounded(
                            Rect::new(sx - 1.0, oy + line.y + 2.0, draw_w + 2.0, line.h - 4.0),
                            3.0,
                            bg_col,
                        );
                    }
                    if seg.code_pad {
                        frame.rounded(
                            Rect::new(sx - 3.0, oy + line.y + 2.5, draw_w + 6.0, line.h - 5.0),
                            4.0,
                            inline_code_bg,
                        );
                    }

                    let color = if line.is_todo_done || line.is_muted {
                        theme.muted_foreground
                    } else if seg.marks.code {
                        inline_code_fg
                    } else if seg.marks.link.is_some() {
                        theme.accent
                    } else if let Some(ref tc) = seg.marks.text_color
                        && let Some(mapped) = map_text_color(&tc.0, dark)
                    {
                        mapped
                    } else {
                        theme.foreground
                    };

                    let font = if line.is_header && !seg.marks.bold {
                        seg.font.weight(FontWeight::SEMIBOLD)
                    } else {
                        seg.font
                    };

                    frame.text_line(font, (sx, sy), &seg.text, TextDirection::Ltr, color, rect);

                    if seg.marks.underline || seg.marks.link.is_some() {
                        frame.rect(Rect::new(sx, sy + 2.2, draw_w, 1.0), color);
                    }
                    if seg.marks.strike || line.is_todo_done {
                        let mid_y = sy - font.size * 0.30;
                        frame.rect(Rect::new(sx, mid_y, draw_w, 1.0), color.alpha(0.85));
                    }
                }
            }

            // 7. 左侧 32px 留白区的 `⋮⋮` 块操作句柄
            for b in &layout.blocks {
                let show_handle = self.hovered_block == Some(b.block_id)
                    || head.block == b.block_id
                    || self.open_block_menu == Some(b.block_id);
                if !show_handle {
                    continue;
                }
                let gr = Rect::new(
                    ox + b.gutter_rect.x,
                    oy + b.gutter_rect.y,
                    b.gutter_rect.w,
                    b.gutter_rect.h,
                );
                let is_open = self.open_block_menu == Some(b.block_id);
                let is_hover = self
                    .pointer_local
                    .is_some_and(|(px, py)| b.gutter_rect.contains(px, py));
                if is_open || is_hover {
                    frame.rounded(
                        gr,
                        4.0,
                        if is_open {
                            theme.accent.alpha(if dark { 0.25 } else { 0.14 })
                        } else {
                            theme.muted
                        },
                    );
                }
                let dot_color = if is_open || is_hover {
                    theme.accent
                } else {
                    theme.muted_foreground.alpha(0.65)
                };
                let start_x = gr.x + (gr.w - 7.0) * 0.5;
                let start_y = gr.y + (gr.h - 11.0) * 0.5;
                for row in 0..3 {
                    for col in 0..2 {
                        frame.rounded(
                            Rect::new(start_x + col as f32 * 4.5, start_y + row as f32 * 4.5, 2.3, 2.3),
                            1.15,
                            dot_color,
                        );
                    }
                }
            }

            // 8. 光标与中文 IME preedit 内联绘制
            if let Some(line_idx) = layout.line_index_for_pos(head) {
                let line = &layout.lines[line_idx];
                let cx_local = line.x_for_offset(head.offset);
                let cy_local = line.y + 2.0;
                let ch = (line.h - 4.0).max(16.0);
                let mut ime_x_local = cx_local;

                if self.focused && !self.preedit.is_empty() {
                    let pfont = line.base_font;
                    let pw = frame.measure_line(pfont, &self.preedit, TextDirection::Ltr);
                    let px = ox + cx_local;
                    let py_base = oy + line.baseline;
                    frame.rounded(
                        Rect::new(px - 1.0, oy + cy_local, pw + 2.0, ch),
                        2.0,
                        if dark {
                            Color::hex(0x273244)
                        } else {
                            Color::hex(0xE8EEFA)
                        },
                    );
                    frame.text_line(
                        pfont,
                        (px, py_base),
                        &self.preedit,
                        TextDirection::Ltr,
                        theme.foreground,
                        rect,
                    );
                    frame.rect(
                        Rect::new(px, py_base + 2.2, pw, 1.0),
                        theme.muted_foreground,
                    );
                    if let Some((cs, ce)) = self.preedit_cursor {
                        let s = self.preedit.floor_char_boundary(cs.min(self.preedit.len()));
                        let e = self.preedit.floor_char_boundary(ce.min(self.preedit.len()));
                        if s < e {
                            let sx0 = frame.caret_x(pfont, &self.preedit, TextDirection::Ltr, s);
                            let sx1 = frame.caret_x(pfont, &self.preedit, TextDirection::Ltr, e);
                            frame.rect(
                                Rect::new(px + sx0, py_base + 2.0, (sx1 - sx0).max(2.0), 2.0),
                                theme.accent,
                            );
                            ime_x_local = cx_local + sx1;
                        } else {
                            ime_x_local = cx_local + frame.caret_x(pfont, &self.preedit, TextDirection::Ltr, s);
                        }
                    } else {
                        ime_x_local = cx_local + pw;
                    }
                }

                computed_caret = Some(Rect::new(ime_x_local, cy_local, 1.5, ch));

                if self.focused && self.session.core().sel.is_collapsed() {
                    frame.rect(
                        Rect::new(ox + ime_x_local, oy + cy_local, 1.5, ch),
                        theme.accent,
                    );
                }
            }
        });

        self.caret_rect = computed_caret;
    }
}

// ── 布局构建引擎 ──────────────────────────────────────────────────────────

struct LayoutCtx<'a> {
    session: &'a RichEditorSession,
    image_cache: &'a mut ImageCache,
    blocks: Vec<BlockHit>,
    lines: Vec<VisualLine>,
    decors: Vec<DrawDecor>,
    cells: Vec<CellHit>,
}

fn build_layout(
    frame: &mut Frame<'_>,
    canvas_w: f32,
    session: &RichEditorSession,
    image_cache: &mut ImageCache,
) -> VisualLayout {
    let width = canvas_w.max(120.0);
    let content_x = GUTTER_W;
    let content_w = (width - GUTTER_W - PAD_RIGHT).max(80.0);

    let mut ctx = LayoutCtx {
        session,
        image_cache,
        blocks: Vec::new(),
        lines: Vec::new(),
        decors: Vec::new(),
        cells: Vec::new(),
    };

    let doc_blocks = &session.doc().blocks;
    let mut y = PAD_TOP;
    for (idx, blk) in doc_blocks.iter().enumerate() {
        y = ctx.layout_block(frame, doc_blocks, idx, blk, content_x, content_w, y, 0, false);
        y += BLOCK_GAP;
    }

    let show_empty_placeholder = matches!(
        doc_blocks.as_slice(),
        [only] if matches!(only.kind, BlockKind::Text) && only.text.is_empty() && only.children.is_empty()
    );
    let placeholder_pos = ctx
        .lines
        .first()
        .map_or((content_x, PAD_TOP + 16.0), |l| (l.x, l.baseline));

    VisualLayout {
        width,
        total_height: (y + PAD_BOTTOM).max(MIN_CANVAS_H),
        blocks: ctx.blocks,
        lines: ctx.lines,
        decors: ctx.decors,
        cells: ctx.cells,
        show_empty_placeholder,
        placeholder_pos,
    }
}

impl<'a> LayoutCtx<'a> {
    #[allow(clippy::too_many_arguments)]
    fn layout_block(
        &mut self,
        frame: &mut Frame<'_>,
        siblings: &[Block],
        sibling_idx: usize,
        blk: &Block,
        x: f32,
        avail_w: f32,
        mut y: f32,
        list_depth: usize,
        muted: bool,
    ) -> f32 {
        let start_y = y;
        let anchor_id = self.session.anchor_of(blk.id).map(str::to_string);
        let plain_text = blk.text.plain_text();
        let gutter_rect = Rect::new(6.0, y, 20.0, 22.0);
        let mut fallback_offset = 0;

        match &blk.kind {
            BlockKind::Heading { level, .. } => {
                let (font_size, line_h, space_top, space_bot, weight, has_rule) = match *level {
                    1 => (22.0, 31.0, 10.0, 8.0, FontWeight::BOLD, true),
                    2 => (18.0, 26.0, 10.0, 6.0, FontWeight::BOLD, true),
                    3 => (15.5, 23.0, 8.0, 4.0, FontWeight::SEMIBOLD, false),
                    _ => (14.5, 22.0, 6.0, 4.0, FontWeight::SEMIBOLD, false),
                };
                if start_y > PAD_TOP + 1.0 {
                    y += space_top;
                }
                let base_font = Font::ui(font_size).weight(weight);
                let h_gutter = Rect::new(6.0, y + (line_h - 22.0) * 0.5, 20.0, 22.0);
                let lines = wrap_rich_text(
                    frame,
                    blk.id,
                    &blk.text,
                    0,
                    x,
                    y,
                    avail_w,
                    base_font,
                    line_h,
                    false,
                    muted,
                    false,
                );
                let end_y = lines.last().map_or(y + line_h, |l| l.y + l.h);
                self.lines.extend(lines);
                y = end_y;
                if has_rule {
                    self.decors.push(DrawDecor::HeadingRule {
                        x,
                        y: y + 3.0,
                        w: avail_w,
                    });
                    y += 7.0;
                }
                y += space_bot;
                self.blocks.push(BlockHit {
                    block_id: blk.id,
                    y: start_y,
                    h: (y - start_y).max(line_h),
                    gutter_rect: h_gutter,
                    plain_text,
                    anchor_id,
                    checkbox_rect: None,
                    timer_rect: None,
                    fallback_offset: 0,
                });
            }
            BlockKind::Text => {
                if let Some((span_tok, _desc)) = self.session.time_directive_of(blk.id) {
                    y = self.layout_time_directive(
                        frame,
                        blk,
                        x,
                        avail_w,
                        y,
                        &span_tok,
                        anchor_id.as_deref(),
                        muted,
                    );
                    fallback_offset = blk.text.len();
                } else {
                    let base_font = Font::ui(14.0);
                    let line_h = 22.0;
                    let lines = wrap_rich_text(
                        frame,
                        blk.id,
                        &blk.text,
                        0,
                        x,
                        y,
                        avail_w,
                        base_font,
                        line_h,
                        false,
                        muted,
                        false,
                    );
                    y = lines.last().map_or(y + line_h, |l| l.y + l.h);
                    self.lines.extend(lines);
                }
                self.blocks.push(BlockHit {
                    block_id: blk.id,
                    y: start_y,
                    h: (y - start_y).max(22.0),
                    gutter_rect,
                    plain_text,
                    anchor_id,
                    checkbox_rect: None,
                    timer_rect: None,
                    fallback_offset,
                });
            }
            BlockKind::Bullet => {
                let marker_w = 20.0;
                let line_h = 22.0;
                self.decors.push(DrawDecor::BulletDot {
                    cx: x + 8.0,
                    cy: y + line_h * 0.5,
                    r: 2.6,
                });
                if let Some((span_tok, _desc)) = self.session.time_directive_of(blk.id) {
                    y = self.layout_time_directive(
                        frame,
                        blk,
                        x + marker_w,
                        (avail_w - marker_w).max(60.0),
                        y,
                        &span_tok,
                        anchor_id.as_deref(),
                        muted,
                    );
                    fallback_offset = blk.text.len();
                } else {
                    let lines = wrap_rich_text(
                        frame,
                        blk.id,
                        &blk.text,
                        0,
                        x + marker_w,
                        y,
                        (avail_w - marker_w).max(60.0),
                        Font::ui(14.0),
                        line_h,
                        false,
                        muted,
                        false,
                    );
                    y = lines.last().map_or(y + line_h, |l| l.y + l.h);
                    self.lines.extend(lines);
                }
                self.blocks.push(BlockHit {
                    block_id: blk.id,
                    y: start_y,
                    h: (y - start_y).max(line_h),
                    gutter_rect,
                    plain_text,
                    anchor_id,
                    checkbox_rect: None,
                    timer_rect: None,
                    fallback_offset,
                });
            }
            BlockKind::Ordered { .. } => {
                let n = ordered_number(siblings, sibling_idx);
                let marker = ordered_marker(n, list_depth);
                let base_font = Font::ui(14.0);
                let mw = frame.measure_line(base_font, &marker, TextDirection::Ltr);
                let marker_w = (mw + 8.0).max(24.0);
                let line_h = 22.0;
                let metrics = frame.metrics(base_font);
                let baseline = y + (line_h - metrics.ascent - metrics.descent) * 0.5 + metrics.ascent;
                self.decors.push(DrawDecor::OrderedMarker {
                    x: x + 2.0,
                    baseline,
                    text: marker,
                    font_size: 14.0,
                });
                let lines = wrap_rich_text(
                    frame,
                    blk.id,
                    &blk.text,
                    0,
                    x + marker_w,
                    y,
                    (avail_w - marker_w).max(60.0),
                    base_font,
                    line_h,
                    false,
                    muted,
                    false,
                );
                y = lines.last().map_or(y + line_h, |l| l.y + l.h);
                self.lines.extend(lines);
                self.blocks.push(BlockHit {
                    block_id: blk.id,
                    y: start_y,
                    h: (y - start_y).max(line_h),
                    gutter_rect,
                    plain_text,
                    anchor_id,
                    checkbox_rect: None,
                    timer_rect: None,
                    fallback_offset: 0,
                });
            }
            BlockKind::Todo { done } => {
                let line_h = 22.0;
                let cb = Rect::new(x + 2.0, y + 3.0, 16.0, 16.0);
                self.decors.push(DrawDecor::Checkbox {
                    rect: cb,
                    done: *done,
                });

                let pill_font = Font::ui(11.0).weight(FontWeight::MEDIUM);
                let timer_w = 24.0;
                let timer_r = Rect::new(x + avail_w - timer_w, y + 1.0, timer_w, 20.0);
                let anchor_r = anchor_id.as_ref().map(|_| {
                    let aw = frame.measure_line(pill_font, "已联动", TextDirection::Ltr) + 12.0;
                    Rect::new(timer_r.x - aw - 6.0, y + 1.0, aw, 20.0)
                });
                self.decors.push(DrawDecor::TodoBadges {
                    anchor_rect: anchor_r,
                    timer_rect: timer_r,
                });

                let right_reserve = if let Some(ar) = anchor_r {
                    (x + avail_w - ar.x) + 10.0
                } else {
                    timer_w + 10.0
                };
                let text_x = x + 26.0;
                let text_w = (avail_w - 26.0 - right_reserve).max(60.0);
                let lines = wrap_rich_text(
                    frame,
                    blk.id,
                    &blk.text,
                    0,
                    text_x,
                    y,
                    text_w,
                    Font::ui(14.0),
                    line_h,
                    *done,
                    muted,
                    false,
                );
                y = lines.last().map_or(y + line_h, |l| l.y + l.h);
                self.lines.extend(lines);
                self.blocks.push(BlockHit {
                    block_id: blk.id,
                    y: start_y,
                    h: (y - start_y).max(line_h),
                    gutter_rect,
                    plain_text,
                    anchor_id,
                    checkbox_rect: Some(cb),
                    timer_rect: Some(timer_r),
                    fallback_offset: 0,
                });
            }
            BlockKind::Quote => {
                let pad_y = 8.0;
                let inner_x = x + 16.0;
                let inner_w = (avail_w - 26.0).max(60.0);
                let decor_slot = self.decors.len();
                self.decors.push(DrawDecor::QuoteBox {
                    bg_rect: Rect::default(),
                    bar_rect: Rect::default(),
                });
                let bh_slot = self.blocks.len();
                self.blocks.push(BlockHit {
                    block_id: blk.id,
                    y: start_y,
                    h: 36.0,
                    gutter_rect,
                    plain_text,
                    anchor_id,
                    checkbox_rect: None,
                    timer_rect: None,
                    fallback_offset: 0,
                });
                y += pad_y;
                if !blk.text.is_empty() || blk.children.is_empty() {
                    let lines = wrap_rich_text(
                        frame,
                        blk.id,
                        &blk.text,
                        0,
                        inner_x,
                        y,
                        inner_w,
                        Font::ui(14.0),
                        22.0,
                        false,
                        true,
                        false,
                    );
                    y = lines.last().map_or(y + 22.0, |l| l.y + l.h);
                    self.lines.extend(lines);
                }
                for (ci, child) in blk.children.iter().enumerate() {
                    if ci > 0 || !blk.text.is_empty() {
                        y += 4.0;
                    }
                    y = self.layout_block(
                        frame,
                        &blk.children,
                        ci,
                        child,
                        inner_x,
                        inner_w,
                        y,
                        list_depth,
                        true,
                    );
                }
                y += pad_y;
                let h = (y - start_y).max(36.0);
                self.decors[decor_slot] = DrawDecor::QuoteBox {
                    bg_rect: Rect::new(x, start_y, avail_w, h),
                    bar_rect: Rect::new(x + 2.0, start_y + 4.0, 3.0, (h - 8.0).max(28.0)),
                };
                self.blocks[bh_slot].h = h;
                return start_y + h;
            }
            BlockKind::Callout {
                emoji, bg, border, ..
            } => {
                let pad_y = 10.0;
                let emoji_x = x + 12.0;
                let emoji_m = frame.metrics(Font::ui(15.0));
                let emoji_baseline = y + pad_y + (22.0 - emoji_m.ascent - emoji_m.descent) * 0.5 + emoji_m.ascent;
                let inner_x = x + 38.0;
                let inner_w = (avail_w - 50.0).max(60.0);
                let decor_slot = self.decors.len();
                self.decors.push(DrawDecor::CalloutCard {
                    rect: Rect::default(),
                    emoji: emoji.clone(),
                    emoji_x,
                    emoji_baseline,
                    bg_name: bg.as_ref().map(|c| c.0.clone()),
                    border_name: border.as_ref().map(|c| c.0.clone()),
                });
                let bh_slot = self.blocks.len();
                self.blocks.push(BlockHit {
                    block_id: blk.id,
                    y: start_y,
                    h: 42.0,
                    gutter_rect,
                    plain_text,
                    anchor_id,
                    checkbox_rect: None,
                    timer_rect: None,
                    fallback_offset: 0,
                });
                y += pad_y;
                if !blk.text.is_empty() || blk.children.is_empty() {
                    let lines = wrap_rich_text(
                        frame,
                        blk.id,
                        &blk.text,
                        0,
                        inner_x,
                        y,
                        inner_w,
                        Font::ui(14.0),
                        22.0,
                        false,
                        muted,
                        false,
                    );
                    y = lines.last().map_or(y + 22.0, |l| l.y + l.h);
                    self.lines.extend(lines);
                }
                for (ci, child) in blk.children.iter().enumerate() {
                    if ci > 0 || !blk.text.is_empty() {
                        y += 4.0;
                    }
                    y = self.layout_block(
                        frame,
                        &blk.children,
                        ci,
                        child,
                        inner_x,
                        inner_w,
                        y,
                        list_depth,
                        muted,
                    );
                }
                y += pad_y;
                let h = (y - start_y).max(42.0);
                self.decors[decor_slot] = DrawDecor::CalloutCard {
                    rect: Rect::new(x, start_y, avail_w, h),
                    emoji: emoji.clone(),
                    emoji_x,
                    emoji_baseline,
                    bg_name: bg.as_ref().map(|c| c.0.clone()),
                    border_name: border.as_ref().map(|c| c.0.clone()),
                };
                self.blocks[bh_slot].h = h;
                return start_y + h;
            }
            BlockKind::Code { lang, .. } => {
                let top_pad = if lang.is_empty() { 10.0 } else { 26.0 };
                let bot_pad = 10.0;
                let side_pad = 12.0;
                let code_lines = wrap_rich_text(
                    frame,
                    blk.id,
                    &blk.text,
                    0,
                    x + side_pad,
                    y + top_pad,
                    (avail_w - side_pad * 2.0).max(60.0),
                    Font::mono(13.0),
                    20.0,
                    false,
                    false,
                    false,
                );
                let inner_end = code_lines
                    .last()
                    .map_or(y + top_pad + 20.0, |l| l.y + l.h);
                self.lines.extend(code_lines);
                let card_h = (inner_end + bot_pad - start_y).max(40.0);
                self.decors.push(DrawDecor::CodeCard {
                    rect: Rect::new(x, start_y, avail_w, card_h),
                    lang: lang.clone(),
                });
                y = start_y + card_h;
                self.blocks.push(BlockHit {
                    block_id: blk.id,
                    y: start_y,
                    h: card_h,
                    gutter_rect,
                    plain_text,
                    anchor_id,
                    checkbox_rect: None,
                    timer_rect: None,
                    fallback_offset: 0,
                });
            }
            BlockKind::Divider => {
                let h = 18.0;
                self.decors.push(DrawDecor::Divider {
                    x,
                    y: y + h * 0.5,
                    w: avail_w,
                });
                y += h;
                self.blocks.push(BlockHit {
                    block_id: blk.id,
                    y: start_y,
                    h,
                    gutter_rect: Rect::new(6.0, start_y, 20.0, h),
                    plain_text,
                    anchor_id,
                    checkbox_rect: None,
                    timer_rect: None,
                    fallback_offset: 0,
                });
            }
            BlockKind::Table(table) => {
                y = self.layout_table(frame, blk.id, table, x, avail_w, y);
                self.blocks.push(BlockHit {
                    block_id: blk.id,
                    y: start_y,
                    h: (y - start_y).max(32.0),
                    gutter_rect,
                    plain_text,
                    anchor_id,
                    checkbox_rect: None,
                    timer_rect: None,
                    fallback_offset: 0,
                });
            }
            BlockKind::Image {
                src,
                caption,
                width,
                height,
                ..
            } => {
                let natural = self.image_cache.get_or_load(src);
                let (box_rect, img_rect) = if let Some((iw, ih)) = natural {
                    let mut tw = width.unwrap_or(iw as f32).max(16.0);
                    let mut th = height.unwrap_or(ih as f32).max(16.0);
                    let max_w = avail_w.max(60.0);
                    let scale_w = if tw > max_w { max_w / tw } else { 1.0 };
                    let scale_h = if th > MAX_IMG_HEIGHT {
                        MAX_IMG_HEIGHT / th
                    } else {
                        1.0
                    };
                    let s = scale_w.min(scale_h);
                    tw *= s;
                    th *= s;
                    let r = Rect::new(x, y + 2.0, tw, th);
                    (r, Some(r))
                } else {
                    let ph = Rect::new(x, y + 2.0, avail_w.min(460.0).max(160.0), 72.0);
                    (ph, None)
                };
                y = box_rect.bottom() + 4.0;
                let (caption_x, caption_baseline) = if let Some(cap) = caption
                    && !cap.is_empty()
                {
                    let cm = frame.metrics(Font::ui(12.0));
                    let base = y + (18.0 - cm.ascent - cm.descent) * 0.5 + cm.ascent;
                    y += 18.0;
                    (x + 2.0, base)
                } else {
                    (x, y)
                };
                self.decors.push(DrawDecor::ImageItem {
                    box_rect,
                    img_rect,
                    url: src.clone(),
                    caption: caption.clone(),
                    caption_x,
                    caption_baseline,
                });
                self.blocks.push(BlockHit {
                    block_id: blk.id,
                    y: start_y,
                    h: (y - start_y).max(40.0),
                    gutter_rect,
                    plain_text: caption.clone().unwrap_or_default(),
                    anchor_id,
                    checkbox_rect: None,
                    timer_rect: None,
                    fallback_offset: 0,
                });
            }
            BlockKind::Grid | BlockKind::Column { .. } => {
                for (ci, child) in blk.children.iter().enumerate() {
                    if ci > 0 {
                        y += 4.0;
                    }
                    y = self.layout_block(
                        frame,
                        &blk.children,
                        ci,
                        child,
                        x,
                        avail_w,
                        y,
                        list_depth,
                        muted,
                    );
                }
                return y;
            }
            other => {
                let label = match other {
                    BlockKind::SubPageList => "子页面列表",
                    BlockKind::Html(h) => h.filename(),
                    BlockKind::Countdown(_) => "倒计时块",
                    BlockKind::File(f) => f.name.as_str(),
                    BlockKind::Embed { .. } => "嵌入块",
                    BlockKind::Board(_) => "画板块",
                    BlockKind::DataTable(_) => "数据表块",
                    BlockKind::Raw { tag, .. } => tag.as_str(),
                    _ => "扩展块",
                };
                let r = Rect::new(x, y, avail_w, 34.0);
                self.decors.push(DrawDecor::PlaceholderCard {
                    rect: r,
                    label: label.to_string(),
                });
                y += 34.0;
                self.blocks.push(BlockHit {
                    block_id: blk.id,
                    y: start_y,
                    h: 34.0,
                    gutter_rect,
                    plain_text: label.to_string(),
                    anchor_id,
                    checkbox_rect: None,
                    timer_rect: None,
                    fallback_offset: 0,
                });
            }
        }

        // 递归渲染嵌套子块（缩进列表、标题折叠子树等）
        if !blk.folded && !blk.children.is_empty() {
            let child_depth = if blk.kind.is_list() {
                list_depth + 1
            } else {
                list_depth
            };
            let child_x = x + INDENT_STEP;
            let child_w = (avail_w - INDENT_STEP).max(60.0);
            for (ci, child) in blk.children.iter().enumerate() {
                y += 4.0;
                y = self.layout_block(
                    frame,
                    &blk.children,
                    ci,
                    child,
                    child_x,
                    child_w,
                    y,
                    child_depth,
                    muted,
                );
            }
        }

        y
    }

    #[allow(clippy::too_many_arguments)]
    fn layout_time_directive(
        &mut self,
        frame: &mut Frame<'_>,
        blk: &Block,
        x: f32,
        avail_w: f32,
        y: f32,
        span_tok: &str,
        anchor: Option<&str>,
        muted: bool,
    ) -> f32 {
        let line_h = 22.0;
        let label = format!("⏱ {span_tok}");
        let pill_font = Font::ui(11.5).weight(FontWeight::MEDIUM);
        let pill_w = frame.measure_line(pill_font, &label, TextDirection::Ltr) + 14.0;
        let pill_r = Rect::new(x, y + 1.0, pill_w, 20.0);

        let anchor_r = anchor.map(|_| {
            let aw = frame.measure_line(pill_font, "已入库", TextDirection::Ltr) + 12.0;
            Rect::new(x + avail_w - aw, y + 1.0, aw, 20.0)
        });

        self.decors.push(DrawDecor::TimePill {
            rect: pill_r,
            label,
            anchor_rect: anchor_r,
        });

        let desc_start = time_desc_byte_start(&blk.text.text, span_tok);
        let desc_rt = if desc_start < blk.text.len() {
            blk.text.slice(desc_start..blk.text.len())
        } else {
            RichText::default()
        };
        let right_reserve = anchor_r.map_or(0.0, |ar| ar.w + 8.0);
        let desc_x = pill_r.right() + 8.0;
        let desc_w = (avail_w - (desc_x - x) - right_reserve).max(60.0);
        let lines = wrap_rich_text(
            frame,
            blk.id,
            &desc_rt,
            desc_start,
            desc_x,
            y,
            desc_w,
            Font::ui(14.0),
            line_h,
            false,
            muted,
            false,
        );
        let end_y = lines.last().map_or(y + line_h, |l| l.y + l.h);
        self.lines.extend(lines);
        end_y
    }

    fn layout_table(
        &mut self,
        frame: &mut Frame<'_>,
        table_id: BlockId,
        table: &Table,
        x: f32,
        avail_w: f32,
        y: f32,
    ) -> f32 {
        let nrows = table.rows.len();
        let ncols = table.ncols();
        if nrows == 0 || ncols == 0 {
            return y + 28.0;
        }

        let mut col_ws = table.widths_in(avail_w);
        let sum: f32 = col_ws.iter().sum();
        if sum > avail_w && sum > 0.0 {
            let scale = avail_w / sum;
            for w in &mut col_ws {
                *w = (*w * scale).max(32.0);
            }
        }
        let total_w: f32 = col_ws.iter().sum();

        let pad_x = 8.0;
        let pad_y = 6.0;
        let min_row_h = 30.0;

        // 预计算每个可见单元格的换行结果和内容高度
        struct TempCell {
            r: usize,
            c: usize,
            rs: usize,
            cs: usize,
            is_header: bool,
            first_block: BlockId,
            content_h: f32,
            lines: Vec<VisualLine>,
        }

        let mut temp_cells = Vec::new();
        let mut row_heights = vec![min_row_h; nrows];

        for (r, row) in table.rows.iter().enumerate() {
            for (c, cell) in row.iter().enumerate() {
                if cell.is_covered() {
                    continue;
                }
                let rs = (cell.rowspan.max(1) as usize).min(nrows - r);
                let cs = (cell.colspan.max(1) as usize).min(ncols - c);
                let cell_w: f32 = col_ws[c..c + cs].iter().sum();
                let inner_w = (cell_w - pad_x * 2.0).max(24.0);
                let is_header = r < table.header_rows || (table.header_col && c == 0);
                let first_block = cell
                    .blocks
                    .first()
                    .map_or(table_id, |b| b.id);

                let mut cy = 0.0;
                let mut cell_lines = Vec::new();
                for (bi, b) in cell.blocks.iter().enumerate() {
                    if bi > 0 {
                        cy += 2.0;
                    }
                    let font = if is_header {
                        Font::ui(13.0).weight(FontWeight::SEMIBOLD)
                    } else {
                        Font::ui(13.0)
                    };
                    let bl = wrap_rich_text(
                        frame,
                        b.id,
                        &b.text,
                        0,
                        0.0,
                        cy,
                        inner_w,
                        font,
                        19.0,
                        false,
                        false,
                        is_header,
                    );
                    cy = bl.last().map_or(cy + 19.0, |l| l.y + l.h);
                    cell_lines.extend(bl);
                }
                if cell_lines.is_empty() {
                    cy = 19.0;
                }
                let needed_h = (cy + pad_y * 2.0).max(min_row_h);
                if rs == 1 {
                    row_heights[r] = row_heights[r].max(needed_h);
                }
                temp_cells.push(TempCell {
                    r,
                    c,
                    rs,
                    cs,
                    is_header,
                    first_block,
                    content_h: needed_h,
                    lines: cell_lines,
                });
            }
        }

        // 补足跨行单元格所需高度
        for tc in &temp_cells {
            if tc.rs > 1 {
                let span_h: f32 = row_heights[tc.r..tc.r + tc.rs].iter().sum();
                if tc.content_h > span_h {
                    let extra = tc.content_h - span_h;
                    row_heights[tc.r + tc.rs - 1] += extra;
                }
            }
        }

        let mut col_xs = Vec::with_capacity(ncols);
        let mut cx = x;
        for w in &col_ws {
            col_xs.push(cx);
            cx += *w;
        }
        let mut row_ys = Vec::with_capacity(nrows);
        let mut ry = y;
        for h in &row_heights {
            row_ys.push(ry);
            ry += *h;
        }
        let total_h = ry - y;

        let mut header_rects = Vec::new();
        let mut cell_rects = Vec::new();

        for mut tc in temp_cells {
            let cell_x = col_xs[tc.c];
            let cell_y = row_ys[tc.r];
            let cell_w: f32 = col_ws[tc.c..tc.c + tc.cs].iter().sum();
            let cell_h: f32 = row_heights[tc.r..tc.r + tc.rs].iter().sum();
            let cell_rect = Rect::new(cell_x, cell_y, cell_w, cell_h);

            if tc.is_header {
                header_rects.push(cell_rect);
            }
            cell_rects.push(cell_rect);

            let dx = cell_x + pad_x;
            let dy = cell_y + pad_y;
            for line in &mut tc.lines {
                line.x += dx;
                line.y += dy;
                line.baseline += dy;
                for seg in &mut line.segments {
                    seg.x += dx;
                    for (_, sx) in &mut seg.stops {
                        *sx += dx;
                    }
                }
            }
            self.lines.extend(tc.lines);
            self.cells.push(CellHit {
                rect: cell_rect,
                table_id,
                row: tc.r,
                col: tc.c,
                first_block: tc.first_block,
            });
        }

        self.decors.push(DrawDecor::TableBg {
            outer_rect: Rect::new(x, y, total_w, total_h),
            header_rects,
            cell_rects,
        });

        ry + 2.0
    }
}

// ── UTF-8 / CJK / ASCII 词级安全换行排版 ─────────────────────────────────

#[allow(clippy::too_many_arguments)]
fn wrap_rich_text(
    frame: &mut Frame<'_>,
    block_id: BlockId,
    rt: &RichText,
    byte_base: usize,
    start_x: f32,
    start_y: f32,
    max_w: f32,
    base_font: Font,
    line_h: f32,
    is_todo_done: bool,
    is_muted: bool,
    is_header: bool,
) -> Vec<VisualLine> {
    let metrics = frame.metrics(base_font);
    let baseline_off = (line_h - metrics.ascent - metrics.descent) * 0.5 + metrics.ascent;

    if rt.is_empty() {
        return vec![VisualLine {
            block_id,
            y: start_y,
            h: line_h,
            baseline: start_y + baseline_off,
            x: start_x,
            byte_start: byte_base,
            byte_end: byte_base,
            base_font,
            is_todo_done,
            is_muted,
            is_header,
            segments: Vec::new(),
        }];
    }

    let mut atoms: Vec<Atom> = Vec::new();
    for (range, marks) in rt.spans() {
        let font = font_for_marks(base_font, marks);
        let seg_str = &rt.text[range.clone()];
        let span_start = range.start;
        // 按 `\n` 切分，保留显式硬换行
        let mut cursor = 0usize;
        for (idx, ch) in seg_str.char_indices() {
            if ch == '\n' {
                if cursor < idx {
                    push_tokens(
                        frame,
                        &seg_str[cursor..idx],
                        byte_base + span_start + cursor,
                        font,
                        marks,
                        &mut atoms,
                    );
                }
                let nl_off = byte_base + span_start + idx;
                atoms.push(Atom::Newline {
                    byte_at: nl_off,
                    byte_after: nl_off + 1,
                });
                cursor = idx + 1;
            }
        }
        if cursor < seg_str.len() {
            push_tokens(
                frame,
                &seg_str[cursor..],
                byte_base + span_start + cursor,
                font,
                marks,
                &mut atoms,
            );
        }
    }

    let max_right = start_x + max_w.max(24.0);
    let mut lines: Vec<VisualLine> = Vec::new();
    let mut cur_y = start_y;
    let mut cur_x = start_x;
    let mut cur_segs: Vec<StyledSegment> = Vec::new();
    let mut line_byte_start = byte_base;
    let mut line_byte_end = byte_base;
    let mut has_content = false;

    for atom in atoms {
        match atom {
            Atom::Newline {
                byte_at,
                byte_after,
            } => {
                finalize_line_stops(frame, start_x, &mut cur_segs);
                lines.push(VisualLine {
                    block_id,
                    y: cur_y,
                    h: line_h,
                    baseline: cur_y + baseline_off,
                    x: start_x,
                    byte_start: line_byte_start,
                    byte_end: byte_at,
                    base_font,
                    is_todo_done,
                    is_muted,
                    is_header,
                    segments: std::mem::take(&mut cur_segs),
                });
                cur_y += line_h;
                cur_x = start_x;
                line_byte_start = byte_after;
                line_byte_end = byte_after;
                has_content = false;
            }
            Atom::Token {
                byte_start,
                byte_end,
                text,
                font,
                marks,
                code_pad,
                width,
                is_ascii_word,
            } => {
                let extra_pad = if code_pad { 6.0 } else { 0.0 };
                let token_total_w = width + extra_pad;
                let overflows = has_content && (cur_x + token_total_w > max_right);

                if overflows && (is_ascii_word || width <= max_w) {
                    finalize_line_stops(frame, start_x, &mut cur_segs);
                    lines.push(VisualLine {
                        block_id,
                        y: cur_y,
                        h: line_h,
                        baseline: cur_y + baseline_off,
                        x: start_x,
                        byte_start: line_byte_start,
                        byte_end: line_byte_end,
                        base_font,
                        is_todo_done,
                        is_muted,
                        is_header,
                        segments: std::mem::take(&mut cur_segs),
                    });
                    cur_y += line_h;
                    cur_x = start_x;
                    line_byte_start = byte_start;
                    has_content = false;
                }

                // 若单个超长单词自身宽于 max_w，则安全按字符切分
                if token_total_w > max_w {
                    for (ci, ch) in text.char_indices() {
                        let ch_str = &text[ci..ci + ch.len_utf8()];
                        let cw = frame.measure_line(font, ch_str, TextDirection::Ltr);
                        if has_content && cur_x + cw + extra_pad > max_right {
                            finalize_line_stops(frame, start_x, &mut cur_segs);
                            lines.push(VisualLine {
                                block_id,
                                y: cur_y,
                                h: line_h,
                                baseline: cur_y + baseline_off,
                                x: start_x,
                                byte_start: line_byte_start,
                                byte_end: line_byte_end,
                                base_font,
                                is_todo_done,
                                is_muted,
                                is_header,
                                segments: std::mem::take(&mut cur_segs),
                            });
                            cur_y += line_h;
                            cur_x = start_x;
                            line_byte_start = byte_start + ci;
                        }
                        append_piece(
                            &mut cur_segs,
                            &mut cur_x,
                            byte_start + ci,
                            byte_start + ci + ch.len_utf8(),
                            ch_str,
                            cw,
                            font,
                            &marks,
                            code_pad,
                        );
                        line_byte_end = byte_start + ci + ch.len_utf8();
                        has_content = true;
                    }
                } else {
                    append_piece(
                        &mut cur_segs,
                        &mut cur_x,
                        byte_start,
                        byte_end,
                        &text,
                        width,
                        font,
                        &marks,
                        code_pad,
                    );
                    line_byte_end = byte_end;
                    has_content = true;
                }
            }
        }
    }

    finalize_line_stops(frame, start_x, &mut cur_segs);
    lines.push(VisualLine {
        block_id,
        y: cur_y,
        h: line_h,
        baseline: cur_y + baseline_off,
        x: start_x,
        byte_start: line_byte_start,
        byte_end: line_byte_end.max(byte_base + rt.len()),
        base_font,
        is_todo_done,
        is_muted,
        is_header,
        segments: cur_segs,
    });

    lines
}

enum Atom {
    Newline {
        byte_at: usize,
        byte_after: usize,
    },
    Token {
        byte_start: usize,
        byte_end: usize,
        text: String,
        font: Font,
        marks: Marks,
        code_pad: bool,
        width: f32,
        is_ascii_word: bool,
    },
}

fn is_ascii_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | ':' | '+' | '@')
}

fn push_tokens(
    frame: &mut Frame<'_>,
    s: &str,
    base_off: usize,
    font: Font,
    marks: &Marks,
    out: &mut Vec<Atom>,
) {
    let code_pad = marks.code;
    let mut it = s.char_indices().peekable();
    while let Some(&(start, ch)) = it.peek() {
        if is_ascii_word_char(ch) {
            it.next();
            let mut end = start + ch.len_utf8();
            while let Some(&(ni, nch)) = it.peek() {
                if is_ascii_word_char(nch) {
                    end = ni + nch.len_utf8();
                    it.next();
                } else {
                    break;
                }
            }
            let slice = &s[start..end];
            let width = frame.measure_line(font, slice, TextDirection::Ltr);
            out.push(Atom::Token {
                byte_start: base_off + start,
                byte_end: base_off + end,
                text: slice.to_string(),
                font,
                marks: marks.clone(),
                code_pad,
                width,
                is_ascii_word: true,
            });
        } else {
            it.next();
            let end = start + ch.len_utf8();
            let slice = &s[start..end];
            let display = if ch == '\u{fffc}' { " " } else { slice };
            let width = frame.measure_line(font, display, TextDirection::Ltr);
            out.push(Atom::Token {
                byte_start: base_off + start,
                byte_end: base_off + end,
                text: display.to_string(),
                font,
                marks: marks.clone(),
                code_pad,
                width,
                is_ascii_word: false,
            });
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn append_piece(
    segs: &mut Vec<StyledSegment>,
    cur_x: &mut f32,
    byte_start: usize,
    byte_end: usize,
    text: &str,
    approx_w: f32,
    font: Font,
    marks: &Marks,
    code_pad: bool,
) {
    if let Some(last) = segs.last_mut()
        && last.marks == *marks
        && last.font == font
        && last.byte_end == byte_start
        && last.code_pad == code_pad
    {
        last.text.push_str(text);
        last.byte_end = byte_end;
        last.w += approx_w;
        *cur_x = last.x + last.w + if code_pad { 3.0 } else { 0.0 };
        return;
    }

    let left_pad = if code_pad { 3.0 } else { 0.0 };
    let x = *cur_x + left_pad;
    segs.push(StyledSegment {
        byte_start,
        byte_end,
        text: text.to_string(),
        x,
        w: approx_w,
        font,
        marks: marks.clone(),
        code_pad,
        stops: Vec::new(),
    });
    *cur_x = x + approx_w + left_pad;
}

/// 在一行拼装完毕后统一用 `frame.advances` 计算每个片段的精确字形宽度与命中坐标（O(n)）。
fn finalize_line_stops(frame: &mut Frame<'_>, start_x: f32, segs: &mut [StyledSegment]) {
    let mut pen_x = start_x;
    for seg in segs {
        let pad = if seg.code_pad { 3.0 } else { 0.0 };
        seg.x = pen_x + pad;
        let chars: Vec<char> = seg.text.chars().collect();
        if chars.is_empty() {
            seg.w = 0.0;
            seg.stops = vec![(seg.byte_start, seg.x)];
            pen_x = seg.x + pad;
            continue;
        }
        let advs = frame.advances(seg.font, &chars);
        let mut stops = Vec::with_capacity(chars.len() + 1);
        let mut acc = 0.0;
        let mut b = seg.byte_start;
        stops.push((b, seg.x));
        for (ch, adv) in chars.into_iter().zip(advs) {
            acc += adv;
            b += ch.len_utf8();
            stops.push((b, seg.x + acc));
        }
        seg.w = acc;
        seg.stops = stops;
        pen_x = seg.x + seg.w + pad;
    }
}

fn font_for_marks(base: Font, marks: &Marks) -> Font {
    if marks.code {
        let mut f = Font::mono((base.size - 1.0).max(11.0));
        if marks.bold {
            f = f.bold();
        }
        if marks.italic {
            f = f.italic();
        }
        return f;
    }
    let mut f = base;
    if marks.bold {
        f = f.bold();
    }
    if marks.italic {
        f = f.italic();
    }
    f
}

// ── 辅助绘图与色板函数 ────────────────────────────────────────────────────

fn draw_pill(
    frame: &mut Frame<'_>,
    rect: Rect,
    label: &str,
    bg: Color,
    border: Color,
    fg: Color,
    clip: Rect,
) {
    let radius = (rect.h * 0.5).min(9.0);
    frame.rounded(rect, radius, bg);
    frame.stroke_rounded(
        rect,
        radius,
        StrokeStyle::new(1.0)
            .cap(LineCap::Round)
            .join(LineJoin::Round),
        border,
        clip,
    );
    let font = Font::ui(11.5).weight(FontWeight::MEDIUM);
    let tw = frame.measure_line(font, label, TextDirection::Ltr);
    let m = frame.metrics(font);
    let tx = rect.x + (rect.w - tw) * 0.5;
    let base = rect.y + (rect.h - m.ascent - m.descent) * 0.5 + m.ascent;
    frame.text_line(font, (tx, base), label, TextDirection::Ltr, fg, clip);
}

fn map_text_color(name: &str, dark: bool) -> Option<Color> {
    let rgba = palette::text_color(name)?;
    let mut c = Color {
        r: rgba.r as f32 / 255.0,
        g: rgba.g as f32 / 255.0,
        b: rgba.b as f32 / 255.0,
        a: rgba.a,
    };
    if dark {
        let lum = 0.2126 * c.r + 0.7152 * c.g + 0.0722 * c.b;
        if lum < 0.35 {
            c = c.mix(Color::hex(0xE8ECF4), 0.38);
        }
    }
    Some(c)
}

fn map_inline_bg(name: &str, dark: bool) -> Option<Color> {
    let rgba = palette::bg_color(name)?;
    let alpha = if dark {
        (rgba.a * 0.38).min(0.42)
    } else {
        rgba.a.min(0.85)
    };
    Some(Color {
        r: rgba.r as f32 / 255.0,
        g: rgba.g as f32 / 255.0,
        b: rgba.b as f32 / 255.0,
        a: alpha,
    })
}

fn map_block_bg(name: &str, dark: bool) -> Option<Color> {
    let rgba = palette::block_bg(name)?;
    let mut c = Color {
        r: rgba.r as f32 / 255.0,
        g: rgba.g as f32 / 255.0,
        b: rgba.b as f32 / 255.0,
        a: rgba.a,
    };
    if dark {
        c = c.mix(Color::hex(0x161B24), 0.72);
    }
    Some(c)
}

fn time_desc_byte_start(raw: &str, span_tok: &str) -> usize {
    let trimmed_end = raw.trim_end();
    let lead_ws = trimmed_end.len() - trimmed_end.trim_start().len();
    let Some(after_tag) = trimmed_end
        .get(lead_ws..)
        .and_then(|s| s.strip_prefix("@time"))
    else {
        return raw.len();
    };
    let ws1 = after_tag.len() - after_tag.trim_start().len();
    let Some(after_tok) = after_tag.get(ws1..).and_then(|s| s.strip_prefix(span_tok)) else {
        return raw.len();
    };
    let ws2 = after_tok.len() - after_tok.trim_start().len();
    let idx = lead_ws + "@time".len() + ws1 + span_tok.len() + ws2;
    raw.floor_char_boundary(idx.min(raw.len()))
}

fn short_image_name(url: &str) -> &str {
    url.rsplit('/').next().filter(|s| !s.is_empty()).unwrap_or(url)
}

fn has_shortcut(shortcuts: &[Shortcut], target: Shortcut) -> bool {
    shortcuts.contains(&target)
}

fn has_shift_for(shortcuts: &[Shortcut], key: Key) -> bool {
    shortcuts
        .iter()
        .any(|s| s.key == KeyCode::Named(key) && s.mods.shift)
}
