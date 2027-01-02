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

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cpui::{
    Color, CursorIcon, Font, FontWeight, Frame, Key, KeyCode, LineCap, LineJoin, Rect, Response,
    Shortcut, Stroke, StrokeStyle, TextDirection, Theme, Ui,
};
use kejian_notes::fdl_core::editor::core::{ordered_marker, ordered_number, Pos, TITLE};
use kejian_notes::fdl_core::model::{Align, Block, BlockId, BlockKind, Inline, Marks, RichText, Table};
use kejian_notes::fdl_core::palette;
use kejian_notes::database::{self, FieldType, Value as DbValue, ViewKind};
use kejian_notes::image_store::{find_inline_markdown_images, storage_rel_from_url};
use kejian_notes::rich_editor::{slash_items, Countdown};
use kejian_notes::{
    code_lang_display_label, detect_code_lang, detect_diagram_kind, diagram_kind_label,
    highlight_code_spans, is_auto_code_lang, is_explicit_plain_lang, rasterize_math_to_rgba,
    render_latex_unicode, resolve_effective_code_lang, CodeHighlightSpan, DiagramKind,
    RasterizedBitmap, RasterizedMathBitmap, RichBlockKind, RichEditorSession, SlashCommand,
    CODE_LANG_OPTIONS,
};

/// `ui.custom_area` / `App::paint` 共享的富文本画布标签。
pub const NOTE_CANVAS_TAG: u32 = 104;

const GUTTER_W: f32 = 32.0;
const PAD_RIGHT: f32 = 16.0;
const PAD_TOP: f32 = 16.0;
const PAD_BOTTOM: f32 = 24.0;
const INDENT_STEP: f32 = 22.0;
const MIN_CANVAS_H: f32 = 500.0;
const MAX_IMG_CACHE: usize = 256;
const MAX_IMG_CACHE_BYTES: usize = 128 * 1024 * 1024;
const MAX_IMG_DECODE_DIM: u32 = 2048;
const MAX_IMG_MAX_DIM: u32 = 16_384;
const MAX_HIGHLIGHT_CACHE: usize = 256;
const MAX_MATH_CACHE: usize = 256;
const MAX_DIAGRAM_CACHE: usize = 64;
const MAX_DIAGRAM_CACHE_BYTES: usize = 48 * 1024 * 1024;
const MAX_DIAGRAM_LAST_READY: usize = 64;
const DIAGRAM_EDIT_DEBOUNCE_MS: u64 = 300;
const MAX_IMG_DEFAULT_HEIGHT: f32 = 360.0;
const MAX_IMG_RESIZED_HEIGHT: f32 = 760.0;
const MAX_INLINE_IMG_HEIGHT: f32 = 260.0;
const MAX_TABLE_INLINE_IMG_HEIGHT: f32 = 180.0;
const MAX_TABLE_IMG_HEIGHT: f32 = 180.0;
const MIN_IMG_WIDTH: f32 = 80.0;
const MAX_IMG_PIXELS: u64 = 33_554_432;
const MAX_CLIPBOARD_PNG_BYTES: usize = 8 * 1024 * 1024;
const BLOCK_GAP: f32 = 6.0;

/// 画布向宿主视图上报的语义事件（延迟派发，不直接耦合数据库/网络）。
#[derive(Debug, Clone, PartialEq)]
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
    OpenWikiLink {
        title: String,
    },
    OpenLink {
        url: String,
    },
    OpenFindBar,
    OpenFindReplaceBar,
    EditEquation {
        pos: Pos,
        source: String,
    },
    EditDatabaseCell {
        block_id: BlockId,
        rec_id: u64,
        field_id: u64,
        field_name: String,
        current_value: String,
    },
    OpenDatabaseInspector {
        block_id: BlockId,
    },
    JumpToBlock {
        block_id: BlockId,
    },
    EnsureCaretVisible {
        top: f32,
        bottom: f32,
    },
    NavBack,
    NavForward,
    ToggleFocusMode,
    CopyText {
        text: String,
    },
    RequestPaste,
    DocumentEdited,
}

/// 待后台渲染的图表/五线谱请求（由 `App::paint` 取出并投递至 worker 线程池）。
pub struct DiagramRenderRequest {
    pub key: u64,
    pub kind: DiagramKind,
    pub source: String,
    pub dark: bool,
    pub max_w: f32,
    pub dpr: f32,
}

/// 富文本画布运行时状态。
pub struct NoteCanvasState {
    pub session: RichEditorSession,
    pub note_id: Option<kejian_core::Id>,
    pub format: kejian_core::NoteFormat,
    pub dirty: bool,
    pub read_only: bool,
    loaded_source_fingerprint: (Option<kejian_core::Id>, u64),
    pub open_block_menu: Option<BlockId>,
    open_block_menu_pos: Option<(f32, f32)>,
    open_lang_picker: Option<CodeLangPickerState>,
    hovered_lang_picker_idx: Option<usize>,
    pub slash_selected_idx: usize,
    pub selected_image: Option<BlockId>,

    last_synced_md: String,
    layout_cache: Option<VisualLayout>,
    layout_key: Option<LayoutKey>,
    layout_dirty: bool,
    layout_rev: u64,
    total_height: f32,
    preedit: String,
    preedit_cursor: Option<(usize, usize)>,
    caret_rect: Option<Rect>,
    pointer_local: Option<(f32, f32)>,
    last_hover_ptr: Option<(f32, f32)>,
    hovered_block: Option<BlockId>,
    hovered_image: Option<BlockId>,
    resizing_image: Option<ImageResizeDrag>,
    dragging_block: Option<BlockDragState>,
    dragging_slash_scrollbar: bool,
    pointer_down: bool,
    dragging_selection: bool,
    focused: bool,
    desired_x: Option<f32>,
    slash_dismissed_at: Option<(BlockId, usize)>,
    slash_scroll_top: usize,
    slash_wheel_accum: f32,
    last_slash_vis_rows: usize,
    visible_viewport: (f32, f32),
    last_canvas_w: f32,
    #[cfg(any(test, debug_assertions))]
    last_screen_rect: Option<Rect>,
    selection_anchor_rect: Option<Rect>,
    hovered_block_menu_idx: Option<usize>,
    hovered_bubble_idx: Option<usize>,
    hovered_img_bar_idx: Option<usize>,
    wikilink_candidates: Arc<Vec<(kejian_core::Id, String, String)>>,
    wikilink_candidates_rev: u64,
    wikilink_spellings_cache: std::cell::RefCell<(
        u64,
        Vec<Option<kejian_notes::fdl_core::spell::Spelling>>,
    )>,
    wikilink_filter_cache: std::cell::RefCell<(u64, String, Vec<(String, String, bool)>)>,
    wikilink_selected_idx: usize,
    wikilink_scroll_top: usize,
    wikilink_wheel_accum: f32,
    last_wikilink_vis_rows: usize,
    wikilink_dismissed_at: Option<(BlockId, usize)>,
    consumed_wheel: bool,
    db_active_view: HashMap<BlockId, usize>,
    db_view_rev: u64,
    db_parse_cache: HashMap<BlockId, (u64, database::Base)>,
    hovered_widget_key: u64,
    find_matches_cache: (u64, String, Vec<(BlockId, usize, usize)>),
    pending_caret_scroll: bool,
    last_slash_query: String,
    last_wikilink_query: String,
    find_query: String,
    find_active_idx: usize,
    image_cache: ImageCache,
    active_note_images: HashSet<String>,
    allow_remote_images: bool,
    highlight_cache: HashMap<(BlockId, u64), Vec<CodeHighlightSpan>>,
    math_cache: HashMap<u64, Result<RasterizedMathBitmap, String>>,
    diagram_cache: HashMap<u64, DiagramCacheEntry>,
    diagram_cache_bytes: usize,
    diagram_last_ready: HashMap<BlockId, (Arc<RasterizedBitmap>, bool)>,
    diagram_debounce: HashMap<BlockId, (u64, Instant)>,
    active_diagram_keys: HashSet<u64>,
    diagram_force_source: HashSet<BlockId>,
    diagram_rev: u64,
    pub sync_diagram_render: bool,
    pending_diagram_requests: Vec<DiagramRenderRequest>,
    pending_image_requests: Vec<String>,
    editing_eq_preview: Option<(Pos, String)>,
    last_dpr_tenths: u16,
    last_synced_height: f32,
    height_sync_needed: bool,
}

enum DiagramCacheEntry {
    Pending,
    Ready(Arc<RasterizedBitmap>, bool),
    Error(String),
}

#[derive(Clone)]
struct InlineMathDraw {
    cache_key: u64,
    w: f32,
    h: f32,
    baseline_y: f32,
}

#[derive(Clone)]
struct InlineImageDraw {
    url: String,
    w: f32,
    h: f32,
    baseline_y: f32,
}

struct CodeLangPickerState {
    block_id: BlockId,
    anchor_x: f32,
    anchor_top: f32,
    anchor_bottom: f32,
    query: String,
    detected_lang: Option<String>,
    selected_idx: usize,
    scroll_top: usize,
    wheel_accum: f32,
    last_vis_rows: usize,
    dragging_scrollbar: bool,
}

#[derive(Clone)]
enum CodeHitAction {
    OpenLangMenu(BlockId, f32, f32, f32),
    CopyCode(String),
    ToggleDiagramSource(BlockId, bool /* currently_editing */),
    EnterDiagramEdit(BlockId),
}

struct CodeActionHit {
    rect: Rect,
    action: CodeHitAction,
}

struct WikiLinkHit {
    rect: Rect,
    target: String,
}

struct LinkHit {
    rect: Rect,
    url: String,
}

struct EquationHit {
    rect: Rect,
    pos: Pos,
    source: String,
}

struct TocHit {
    rect: Rect,
    block_id: BlockId,
}

#[derive(Clone)]
enum DbAction {
    SwitchView(usize),
    AddRow,
    OpenInspector,
    ToggleSort(u64),
    ToggleCheckbox(u64, u64),
    CycleSelect(u64, u64),
    EditCell {
        rec_id: u64,
        field_id: u64,
        field_name: String,
        current_value: String,
    },
}

struct DbWidgetHit {
    rect: Rect,
    block_id: BlockId,
    action: DbAction,
}

struct DbRenderCell {
    rect: Rect,
    text: String,
    kind: DbCellDrawKind,
}

enum DbCellDrawKind {
    Text { muted: bool, is_formula: bool },
    Header { sort_label: &'static str },
    Checkbox { checked: bool },
    Pill { color_slot: u8 },
    Progress { ratio: f32 },
    Stat,
}

struct DbKanbanCard {
    rect: Rect,
    title: String,
    meta: String,
    advance_rect: Rect,
}

struct DbKanbanCol {
    header_rect: Rect,
    col_rect: Rect,
    title: String,
    count: usize,
    cards: Vec<DbKanbanCard>,
}

enum DrawDecorDbBody {
    Grid {
        headers: Vec<DbRenderCell>,
        rows: Vec<Vec<DbRenderCell>>,
        stats: Vec<DbRenderCell>,
    },
    Kanban {
        cols: Vec<DbKanbanCol>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ImageHandleSide {
    Left,
    Right,
    Corner,
}

#[derive(Clone, Copy, Debug)]
struct ImageResizeDrag {
    block_id: BlockId,
    side: ImageHandleSide,
    start_x: f32,
    start_w: f32,
    avail_w: f32,
    changed: bool,
}

#[derive(Clone, Copy, Debug)]
struct BlockDragState {
    source_id: BlockId,
    start_y: f32,
    active: bool,
    target: Option<(BlockId, bool, f32)>,
}

struct ImageHit {
    block_id: BlockId,
    box_rect: Rect,
    avail_w: f32,
    left_handle: Rect,
    right_handle: Rect,
    corner_handle: Rect,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LayoutKey {
    revision: u64,
    db_view_rev: u64,
    diagram_rev: u64,
    dpr_tenths: u16,
    width_px: i32,
    dark: bool,
    eq_preview_hash: u64,
    inline_img_caret_hash: u64,
    allow_remote_images: bool,
    active_diagram_block: Option<BlockId>,
    force_src_hash: u64,
    preedit: String,
    preedit_cursor: Option<(usize, usize)>,
}

struct DecodedImage {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

enum ImageCacheEntry {
    Pending,
    Ready(DecodedImage),
    Missing,
}

#[derive(Default)]
struct ImageCache {
    entries: HashMap<String, ImageCacheEntry>,
    order: VecDeque<String>,
    total_bytes: usize,
    ready_count: usize,
}

impl ImageCache {
    fn entry_bytes(entry: &ImageCacheEntry) -> usize {
        match entry {
            ImageCacheEntry::Ready(img) => img.rgba.len(),
            ImageCacheEntry::Pending | ImageCacheEntry::Missing => 0,
        }
    }

    fn touch(&mut self, url: &str) {
        if self.order.back().map(String::as_str) != Some(url) {
            if let Some(pos) = self.order.iter().position(|k| k == url) {
                if let Some(key) = self.order.remove(pos) {
                    self.order.push_back(key);
                }
            }
        }
    }

    fn evict_if_needed(
        &mut self,
        incoming_key: &str,
        incoming_bytes: usize,
        protected: &HashSet<String>,
    ) {
        if incoming_bytes == 0 {
            return;
        }
        // 第一轮：仅淘汰非当前笔记活跃集、非 Pending 的最旧条目
        let mut idx = 0usize;
        while (self.ready_count >= MAX_IMG_CACHE
            || self.total_bytes.saturating_add(incoming_bytes) > MAX_IMG_CACHE_BYTES)
            && idx < self.order.len()
        {
            let can_evict = {
                let k = &self.order[idx];
                k != incoming_key
                    && !protected.contains(k)
                    && !matches!(self.entries.get(k), Some(ImageCacheEntry::Pending))
            };
            if can_evict {
                if let Some(key) = self.order.remove(idx)
                    && let Some(removed) = self.entries.remove(&key)
                {
                    if matches!(removed, ImageCacheEntry::Ready(_)) {
                        self.ready_count = self.ready_count.saturating_sub(1);
                    }
                    self.total_bytes = self.total_bytes.saturating_sub(Self::entry_bytes(&removed));
                }
            } else {
                idx += 1;
            }
        }
        // 第二轮：仅在硬字节预算仍超限时淘汰当前笔记中最旧的 Ready 条目（防 OOM）
        let mut idx2 = 0usize;
        while self.total_bytes.saturating_add(incoming_bytes) > MAX_IMG_CACHE_BYTES
            && idx2 < self.order.len()
        {
            let can_evict = {
                let k = &self.order[idx2];
                k != incoming_key && matches!(self.entries.get(k), Some(ImageCacheEntry::Ready(_)))
            };
            if can_evict {
                if let Some(key) = self.order.remove(idx2)
                    && let Some(removed) = self.entries.remove(&key)
                {
                    self.ready_count = self.ready_count.saturating_sub(1);
                    self.total_bytes = self.total_bytes.saturating_sub(Self::entry_bytes(&removed));
                }
            } else {
                idx2 += 1;
            }
        }
    }

    fn insert_entry(&mut self, url: String, entry: ImageCacheEntry) {
        let new_bytes = Self::entry_bytes(&entry);
        let new_is_ready = matches!(entry, ImageCacheEntry::Ready(_));
        if let Some(old) = self.entries.insert(url.clone(), entry) {
            if matches!(old, ImageCacheEntry::Ready(_)) {
                self.ready_count = self.ready_count.saturating_sub(1);
            }
            self.total_bytes = self.total_bytes.saturating_sub(Self::entry_bytes(&old));
            self.touch(&url);
        } else {
            self.order.push_back(url);
        }
        if new_is_ready {
            self.ready_count += 1;
        }
        self.total_bytes = self.total_bytes.saturating_add(new_bytes);
    }

    fn get_dims_or_queue(
        &mut self,
        url: &str,
        sync_load: bool,
        pending: &mut Vec<String>,
        protected: &HashSet<String>,
    ) -> Option<(u32, u32)> {
        if let Some(entry) = self.entries.get(url) {
            let dims = match entry {
                ImageCacheEntry::Ready(img) => Some((img.width, img.height)),
                ImageCacheEntry::Pending | ImageCacheEntry::Missing => None,
            };
            self.touch(url);
            return dims;
        }
        if sync_load {
            let decoded = load_storage_image(url);
            let dims = decoded.as_ref().map(|img| (img.width, img.height));
            let incoming_bytes = decoded.as_ref().map_or(0, |img| img.rgba.len());
            self.evict_if_needed(url, incoming_bytes, protected);
            self.insert_entry(
                url.to_string(),
                match decoded {
                    Some(img) => ImageCacheEntry::Ready(img),
                    None => ImageCacheEntry::Missing,
                },
            );
            return dims;
        }
        self.insert_entry(url.to_string(), ImageCacheEntry::Pending);
        pending.push(url.to_string());
        None
    }

    fn apply_decoded(
        &mut self,
        url: String,
        decoded: Option<(u32, u32, Vec<u8>)>,
        protected: &HashSet<String>,
    ) {
        let incoming_bytes = decoded.as_ref().map_or(0, |(_, _, rgba)| rgba.len());
        let prev_bytes = self.entries.get(&url).map_or(0, Self::entry_bytes);
        if incoming_bytes > prev_bytes {
            self.evict_if_needed(&url, incoming_bytes.saturating_sub(prev_bytes), protected);
        }
        let entry = match decoded {
            Some((width, height, rgba)) => ImageCacheEntry::Ready(DecodedImage {
                width,
                height,
                rgba,
            }),
            None => ImageCacheEntry::Missing,
        };
        self.insert_entry(url, entry);
    }

    fn is_pending(&self, url: &str) -> bool {
        matches!(self.entries.get(url), Some(ImageCacheEntry::Pending))
    }

    fn remove_if_pending(&mut self, url: &str) {
        if matches!(self.entries.get(url), Some(ImageCacheEntry::Pending)) {
            self.entries.remove(url);
            if let Some(pos) = self.order.iter().position(|k| k == url) {
                self.order.remove(pos);
            }
        }
    }

    #[cfg(test)]
    fn ready_count(&self) -> usize {
        self.ready_count
    }

    fn get_cached(&self, url: &str) -> Option<&DecodedImage> {
        match self.entries.get(url) {
            Some(ImageCacheEntry::Ready(img)) => Some(img),
            _ => None,
        }
    }

    fn clear_missing(&mut self) {
        self.entries.retain(|_, v| !matches!(v, ImageCacheEntry::Missing));
        self.order.retain(|k| self.entries.contains_key(k));
    }

    fn clear_remote_and_missing(&mut self) {
        let mut new_bytes = 0usize;
        let mut new_ready = 0usize;
        self.entries.retain(|k, v| {
            let drop = crate::remote_image::is_remote_image_url(k)
                || matches!(v, ImageCacheEntry::Missing);
            if !drop {
                new_bytes = new_bytes.saturating_add(Self::entry_bytes(v));
                if matches!(v, ImageCacheEntry::Ready(_)) {
                    new_ready += 1;
                }
            }
            !drop
        });
        self.order.retain(|k| self.entries.contains_key(k));
        self.total_bytes = new_bytes;
        self.ready_count = new_ready;
    }

    fn clear_all(&mut self) {
        self.entries.clear();
        self.entries.shrink_to_fit();
        self.order.clear();
        self.order.shrink_to_fit();
        self.total_bytes = 0;
        self.ready_count = 0;
    }

    #[cfg(any(test, debug_assertions))]
    fn insert_rgba(&mut self, url: &str, width: u32, height: u32, rgba: Vec<u8>) {
        let incoming_bytes = rgba.len();
        let empty = HashSet::new();
        self.evict_if_needed(url, incoming_bytes, &empty);
        self.insert_entry(
            url.to_string(),
            ImageCacheEntry::Ready(DecodedImage {
                width,
                height,
                rgba,
            }),
        );
    }
}

/// 供后台 worker `spawn_blocking` 调用的图片解码函数（安全校验路径、像素上限与超长边降采样）。
pub(crate) fn decode_storage_image_raw(url: &str) -> Option<(u32, u32, Vec<u8>)> {
    load_storage_image(url).map(|img| (img.width, img.height, img.rgba))
}

/// 供后台 worker 解码远端或缓存图片字节（复用统一的像素上限与降采样逻辑）。
pub(crate) fn decode_image_bytes_raw(
    bytes: &[u8],
    ext_hint: Option<&str>,
) -> Option<(u32, u32, Vec<u8>)> {
    match decode_image_bytes(bytes, ext_hint) {
        Ok(img) => Some((img.width, img.height, img.rgba)),
        Err(err) => {
            tracing::warn!("解码图片字节失败 ext={ext_hint:?}: {err}");
            None
        }
    }
}

fn is_renderable_image_url(url: &str, allow_remote: bool) -> bool {
    storage_rel_from_url(url).is_some()
        || (allow_remote && crate::remote_image::is_remote_image_url(url))
}

fn image_format_from_ext(ext: &str) -> Option<image::ImageFormat> {
    match ext.to_ascii_lowercase().as_str() {
        "webp" => Some(image::ImageFormat::WebP),
        "png" => Some(image::ImageFormat::Png),
        "jpg" | "jpeg" => Some(image::ImageFormat::Jpeg),
        "gif" => Some(image::ImageFormat::Gif),
        "bmp" => Some(image::ImageFormat::Bmp),
        "ico" => Some(image::ImageFormat::Ico),
        "tif" | "tiff" => Some(image::ImageFormat::Tiff),
        _ => None,
    }
}

fn decode_image_bytes(bytes: &[u8], ext_hint: Option<&str>) -> Result<DecodedImage, String> {
    if bytes.is_empty() {
        return Err("图片内容为空".to_string());
    }
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_IMG_MAX_DIM);
    limits.max_image_height = Some(MAX_IMG_MAX_DIM);
    limits.max_alloc = Some(128 * 1024 * 1024);

    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| format!("识别图片格式失败：{e}"))?;
    if reader.format().is_none()
        && let Some(fmt) = ext_hint.and_then(image_format_from_ext)
    {
        reader.set_format(fmt);
    }
    reader.limits(limits);
    let img = reader.decode().map_err(|e| format!("解码图片失败：{e}"))?;
    let w = img.width();
    let h = img.height();
    if w == 0
        || h == 0
        || w > MAX_IMG_MAX_DIM
        || h > MAX_IMG_MAX_DIM
        || u64::from(w) * u64::from(h) > MAX_IMG_PIXELS
    {
        return Err(format!("图片尺寸超出限制：{w}x{h}"));
    }
    let img = if w > MAX_IMG_DECODE_DIM || h > MAX_IMG_DECODE_DIM {
        img.resize(
            MAX_IMG_DECODE_DIM,
            MAX_IMG_DECODE_DIM,
            image::imageops::FilterType::Triangle,
        )
    } else {
        img
    };
    let rgba = img.to_rgba8();
    Ok(DecodedImage {
        width: rgba.width(),
        height: rgba.height(),
        rgba: rgba.into_raw(),
    })
}

fn load_storage_image(url: &str) -> Option<DecodedImage> {
    let rel = storage_rel_from_url(url)?;
    let bytes = match kejian_core::storage::Storage::default().get("local", rel) {
        Ok(b) => b,
        Err(err) => {
            tracing::warn!("加载笔记图片失败 url={url}: {err}");
            return None;
        }
    };
    let ext_hint = rel.rsplit_once('.').map(|(_, ext)| ext);
    match decode_image_bytes(&bytes, ext_hint) {
        Ok(img) => Some(img),
        Err(err) => {
            tracing::warn!("解码笔记图片失败 url={url}: {err}");
            None
        }
    }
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
    fg_override: Option<Color>,
    inline_math: Option<InlineMathDraw>,
    inline_image: Option<InlineImageDraw>,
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
    col_x: f32,
    col_w: f32,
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
    x: f32,
    w: f32,
    y: f32,
    h: f32,
    gutter_rect: Rect,
    fold_rect: Option<Rect>,
    is_folded: bool,
    is_empty_para: bool,
    plain_text: String,
    anchor_id: Option<String>,
    checkbox_rect: Option<Rect>,
    timer_rect: Option<Rect>,
    fallback_offset: usize,
}

struct ColumnHit {
    rect: Rect,
    col_id: BlockId,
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
        lang_label: String,
        auto_detected: bool,
        lang_rect: Rect,
        copy_rect: Rect,
        toggle_rect: Option<Rect>,
        toggle_label: Option<&'static str>,
    },
    DiagramCard {
        rect: Rect,
        label: String,
        cache_key: u64,
        last_ready_block: Option<BlockId>,
        is_pending: bool,
        err_msg: Option<String>,
        prefer_light_paper: bool,
        lang_rect: Option<Rect>,
        lang_badge: Option<String>,
        copy_rect: Option<Rect>,
        toggle_rect: Option<Rect>,
        toggle_label: Option<&'static str>,
    },
    Divider {
        x: f32,
        y: f32,
        w: f32,
    },
    ColumnDivider {
        x: f32,
        y: f32,
        h: f32,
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
    FoldBadge {
        block_id: BlockId,
        rect: Rect,
        label: String,
    },
    BlockBgTint {
        rect: Rect,
        color_name: String,
    },
    DisplayEquationCard {
        rect: Rect,
        rendered: String,
        raw: String,
        cache_key: Option<u64>,
        bitmap_size: Option<(f32, f32)>,
        err_msg: Option<String>,
    },
    InlineDbCard {
        rect: Rect,
        title: String,
        view_tabs: Vec<(Rect, String, bool)>,
        add_row_rect: Rect,
        inspector_rect: Rect,
        body: DrawDecorDbBody,
    },
    TocCard {
        rect: Rect,
        items: Vec<(Rect, u8, String)>,
    },
    CountdownCard {
        rect: Rect,
        headline: String,
        detail: String,
    },
}

impl DrawDecor {
    fn y_span(&self) -> (f32, f32) {
        match self {
            DrawDecor::HeadingRule { y, .. } | DrawDecor::Divider { y, .. } => (*y - 2.0, *y + 3.0),
            DrawDecor::ColumnDivider { y, h, .. } => (*y, *y + *h),
            DrawDecor::BulletDot { cy, r, .. } => (*cy - *r, *cy + *r),
            DrawDecor::OrderedMarker {
                baseline,
                font_size,
                ..
            } => (*baseline - *font_size, *baseline + 6.0),
            DrawDecor::Checkbox { rect, .. }
            | DrawDecor::TimePill { rect, .. }
            | DrawDecor::CalloutCard { rect, .. }
            | DrawDecor::CodeCard { rect, .. }
            | DrawDecor::DiagramCard { rect, .. }
            | DrawDecor::PlaceholderCard { rect, .. }
            | DrawDecor::FoldBadge { rect, .. }
            | DrawDecor::BlockBgTint { rect, .. }
            | DrawDecor::DisplayEquationCard { rect, .. }
            | DrawDecor::InlineDbCard { rect, .. }
            | DrawDecor::TocCard { rect, .. }
            | DrawDecor::CountdownCard { rect, .. } => (rect.y, rect.y + rect.h),
            DrawDecor::TodoBadges {
                anchor_rect,
                timer_rect,
            } => {
                let y0 = anchor_rect
                    .map_or(timer_rect.y, |a| a.y.min(timer_rect.y));
                let y1 = anchor_rect
                    .map_or(timer_rect.y + timer_rect.h, |a| {
                        (a.y + a.h).max(timer_rect.y + timer_rect.h)
                    });
                (y0, y1)
            }
            DrawDecor::QuoteBox { bg_rect, bar_rect } => (
                bg_rect.y.min(bar_rect.y),
                (bg_rect.y + bg_rect.h).max(bar_rect.y + bar_rect.h),
            ),
            DrawDecor::TableBg { outer_rect, .. } => (outer_rect.y, outer_rect.y + outer_rect.h),
            DrawDecor::ImageItem {
                box_rect,
                caption,
                caption_baseline,
                ..
            } => {
                let y1 = if caption.is_some() {
                    (box_rect.y + box_rect.h).max(*caption_baseline + 6.0)
                } else {
                    box_rect.y + box_rect.h
                };
                (box_rect.y, y1)
            }
        }
    }
}

struct VisualLayout {
    total_height: f32,
    blocks: Vec<BlockHit>,
    columns: Vec<ColumnHit>,
    lines: Vec<VisualLine>,
    decors: Vec<DrawDecor>,
    cells: Vec<CellHit>,
    images: Vec<ImageHit>,
    wikilinks: Vec<WikiLinkHit>,
    links: Vec<LinkHit>,
    equations: Vec<EquationHit>,
    tocs: Vec<TocHit>,
    db_hits: Vec<DbWidgetHit>,
    code_actions: Vec<CodeActionHit>,
    show_empty_placeholder: bool,
    placeholder_pos: (f32, f32),
}

impl VisualLayout {
    fn hit_block_at(&self, px: f32, py: f32) -> Option<&BlockHit> {
        self.blocks.iter().rev().find(|b| {
            py >= b.y
                && py < b.y + b.h
                && ((px >= b.x - 6.0 && px <= b.x + b.w + 6.0) || b.gutter_rect.contains(px, py))
        })
    }

    fn hit_column_at(&self, px: f32, py: f32) -> Option<&ColumnHit> {
        self.columns.iter().rev().find(|c| c.rect.contains(px, py))
    }

    fn hit_pos(&self, px: f32, py: f32) -> Option<Pos> {
        // 1. 优先命中具体视觉行（同时校验水平分栏边界，防止跨栏误命中）
        if let Some(line) = self.lines.iter().rev().find(|l| {
            py >= l.y
                && py < l.y + l.h
                && px >= l.col_x - 6.0
                && px <= l.col_x + l.col_w + 6.0
        }) {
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
        // 3. 命中嵌套/多栏分栏空白区：严格在最内层该栏的视觉行内就近吸附
        if let Some(col) = self.hit_column_at(px, py) {
            let col_lines: Vec<_> = self
                .lines
                .iter()
                .filter(|l| {
                    l.col_x >= col.rect.x - 2.0
                        && l.col_x + l.col_w <= col.rect.x + col.rect.w + 2.0
                        && l.y >= col.rect.y - 2.0
                        && l.y <= col.rect.y + col.rect.h + 2.0
                })
                .collect();
            if let Some(closest) = col_lines.into_iter().min_by(|a, b| {
                let da = (py - (a.y + a.h * 0.5)).abs();
                let db = (py - (b.y + b.h * 0.5)).abs();
                da.total_cmp(&db)
            }) {
                return Some(Pos::new(closest.block_id, closest.offset_for_x(px)));
            }
        }
        // 4. 命中块带空白处（如 @time 胶囊区或行间距）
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
            if let Some(line) = self.lines.iter().find(|l| {
                l.y >= b.y
                    && l.y < b.y + b.h
                    && l.col_x >= b.x - 6.0
                    && l.col_x <= b.x + b.w + 6.0
            }) {
                return Some(Pos::new(line.block_id, line.offset_for_x(px)));
            }
            return Some(Pos::new(b.block_id, b.fallback_offset));
        }
        // 5. 越界回落到首行或末行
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
    pub fn new_from_markdown(note_id: Option<kejian_core::Id>, title: &str, md: &str) -> Self {
        Self::new_from_note(note_id, title, md, kejian_core::NoteFormat::Markdown)
    }

    fn source_fingerprint(title: &str, body: &str, format: kejian_core::NoteFormat) -> u64 {
        let mut h = DefaultHasher::new();
        title.hash(&mut h);
        body.hash(&mut h);
        format.as_str().hash(&mut h);
        h.finish()
    }

    pub fn is_composing_ime(&self) -> bool {
        !self.preedit.is_empty()
    }

    pub fn clear_missing_image_cache(&mut self) {
        self.image_cache.clear_missing();
        self.invalidate_layout();
    }

    pub fn set_allow_remote_images(&mut self, allow: bool) {
        if self.allow_remote_images != allow {
            self.allow_remote_images = allow;
            self.invalidate_layout();
        }
    }

    pub fn clear_remote_image_cache(&mut self) {
        self.image_cache.clear_remote_and_missing();
        self.invalidate_layout();
    }

    pub fn replace_image_url(&mut self, from_url: &str, to_url: &str) -> bool {
        let changed = self.session.replace_image_url(from_url, to_url);
        if changed {
            if self.active_note_images.remove(from_url) {
                self.active_note_images.insert(to_url.to_string());
            }
            self.invalidate_layout();
        }
        changed
    }

    pub fn mark_synced_image_url_replaced(&mut self, title: &str, from_url: &str, to_url: &str) {
        if let Some(updated) = kejian_notes::rewrite_note_image_url(
            &self.last_synced_md,
            self.format,
            from_url,
            to_url,
        ) {
            self.loaded_source_fingerprint = (
                self.note_id,
                Self::source_fingerprint(title, &updated, self.format),
            );
            self.last_synced_md = updated;
        }
    }

    /// 关窗退居托盘时释放全部可重建的渲染/解码/检索/候选缓存与瞬态交互状态，保留编辑会话与脏标记。
    pub fn release_render_caches(&mut self) {
        self.image_cache.clear_all();
        self.active_note_images.clear();
        self.highlight_cache.clear();
        self.highlight_cache.shrink_to_fit();
        self.math_cache.clear();
        self.math_cache.shrink_to_fit();
        self.diagram_cache.clear();
        self.diagram_cache.shrink_to_fit();
        self.diagram_cache_bytes = 0;
        self.diagram_last_ready.clear();
        self.diagram_last_ready.shrink_to_fit();
        self.diagram_debounce.clear();
        self.diagram_debounce.shrink_to_fit();
        self.active_diagram_keys.clear();
        self.active_diagram_keys.shrink_to_fit();
        self.pending_diagram_requests.clear();
        self.pending_image_requests.clear();
        self.last_synced_height = 0.0;
        self.height_sync_needed = false;
        self.layout_cache = None;
        self.layout_key = None;
        self.layout_dirty = true;
        self.layout_rev = self.layout_rev.wrapping_add(1).max(1);
        self.db_parse_cache.clear();
        self.db_parse_cache.shrink_to_fit();
        self.find_matches_cache.0 = u64::MAX;
        self.find_matches_cache.1.clear();
        self.find_matches_cache.1.shrink_to_fit();
        self.find_matches_cache.2.clear();
        self.find_matches_cache.2.shrink_to_fit();
        self.wikilink_candidates = Arc::new(Vec::new());
        self.wikilink_candidates_rev = 0;
        *self.wikilink_spellings_cache.borrow_mut() = (u64::MAX, Vec::new());
        *self.wikilink_filter_cache.borrow_mut() = (u64::MAX, String::new(), Vec::new());
        self.open_block_menu = None;
        self.open_block_menu_pos = None;
        self.open_lang_picker = None;
        self.hovered_lang_picker_idx = None;
        self.pointer_local = None;
        self.last_hover_ptr = None;
        self.hovered_block = None;
        self.hovered_image = None;
        self.resizing_image = None;
        self.dragging_block = None;
        self.dragging_slash_scrollbar = false;
        self.pointer_down = false;
        self.dragging_selection = false;
        self.focused = false;
        self.selection_anchor_rect = None;
        self.hovered_block_menu_idx = None;
        self.hovered_bubble_idx = None;
        self.hovered_img_bar_idx = None;
    }

    #[cfg(any(test, debug_assertions))]
    pub fn cached_image_count(&self) -> usize {
        self.image_cache.entries.len()
    }

    #[cfg(any(test, debug_assertions))]
    pub fn has_layout_cache(&self) -> bool {
        self.layout_cache.is_some()
    }

    pub fn mark_synced_snapshot(
        &mut self,
        note_id: Option<kejian_core::Id>,
        title: &str,
        body: &str,
        format: kejian_core::NoteFormat,
    ) {
        self.loaded_source_fingerprint = (note_id, Self::source_fingerprint(title, body, format));
        self.last_synced_md = body.to_string();
        self.format = format;
    }

    pub fn matches_loaded_snapshot(
        &self,
        note_id: Option<kejian_core::Id>,
        title: &str,
        body: &str,
        format: kejian_core::NoteFormat,
    ) -> bool {
        self.loaded_source_fingerprint == (note_id, Self::source_fingerprint(title, body, format))
    }

    pub fn new_from_note(
        note_id: Option<kejian_core::Id>,
        title: &str,
        body: &str,
        format: kejian_core::NoteFormat,
    ) -> Self {
        let fp = (note_id, Self::source_fingerprint(title, body, format));
        Self {
            session: RichEditorSession::from_note_body(body, title, format),
            note_id,
            format,
            dirty: false,
            read_only: false,
            loaded_source_fingerprint: fp,
            open_block_menu: None,
            open_block_menu_pos: None,
            open_lang_picker: None,
            hovered_lang_picker_idx: None,
            slash_selected_idx: 0,
            selected_image: None,
            last_synced_md: body.to_string(),
            layout_cache: None,
            layout_key: None,
            layout_dirty: true,
            layout_rev: 1,
            total_height: MIN_CANVAS_H,
            preedit: String::new(),
            preedit_cursor: None,
            caret_rect: None,
            pointer_local: None,
            last_hover_ptr: None,
            hovered_block: None,
            hovered_image: None,
            resizing_image: None,
            dragging_block: None,
            dragging_slash_scrollbar: false,
            pointer_down: false,
            dragging_selection: false,
            focused: false,
            desired_x: None,
            slash_dismissed_at: None,
            slash_scroll_top: 0,
            slash_wheel_accum: 0.0,
            last_slash_vis_rows: SLASH_MAX_VISIBLE,
            visible_viewport: (0.0, MIN_CANVAS_H),
            last_canvas_w: 720.0,
            #[cfg(any(test, debug_assertions))]
            last_screen_rect: None,
            selection_anchor_rect: None,
            hovered_block_menu_idx: None,
            hovered_bubble_idx: None,
            hovered_img_bar_idx: None,
            wikilink_candidates: Arc::new(Vec::new()),
            wikilink_candidates_rev: 0,
            wikilink_spellings_cache: std::cell::RefCell::new((u64::MAX, Vec::new())),
            wikilink_filter_cache: std::cell::RefCell::new((u64::MAX, String::new(), Vec::new())),
            wikilink_selected_idx: 0,
            wikilink_scroll_top: 0,
            wikilink_wheel_accum: 0.0,
            last_wikilink_vis_rows: SLASH_MAX_VISIBLE,
            wikilink_dismissed_at: None,
            consumed_wheel: false,
            db_active_view: HashMap::new(),
            db_view_rev: 0,
            db_parse_cache: HashMap::new(),
            hovered_widget_key: 0,
            find_matches_cache: (u64::MAX, String::new(), Vec::new()),
            pending_caret_scroll: false,
            last_slash_query: String::new(),
            last_wikilink_query: String::new(),
            find_query: String::new(),
            find_active_idx: 0,
            image_cache: ImageCache::default(),
            active_note_images: HashSet::new(),
            allow_remote_images: true,
            highlight_cache: HashMap::new(),
            math_cache: HashMap::new(),
            diagram_cache: HashMap::new(),
            diagram_cache_bytes: 0,
            diagram_last_ready: HashMap::new(),
            diagram_debounce: HashMap::new(),
            active_diagram_keys: HashSet::new(),
            diagram_force_source: HashSet::new(),
            diagram_rev: 0,
            sync_diagram_render: false,
            pending_diagram_requests: Vec::new(),
            pending_image_requests: Vec::new(),
            editing_eq_preview: None,
            last_dpr_tenths: 10,
            last_synced_height: 0.0,
            height_sync_needed: false,
        }
    }

    /// 写入后台异步光栅化完成的图表/五线谱结果，丢弃已不再活跃的中间态并按条目+字节上限淘汰旧缓存。
    pub fn apply_diagram_render(
        &mut self,
        key: u64,
        result: Result<(RasterizedBitmap, bool), String>,
    ) {
        if !self.active_diagram_keys.is_empty()
            && !self.active_diagram_keys.contains(&key)
            && !matches!(self.diagram_cache.get(&key), Some(DiagramCacheEntry::Pending))
        {
            return;
        }
        // 若 key 虽曾派发但已不在当前文档活跃图表集合中，且为正常结果，直接丢弃防中间态膨胀
        if !self.active_diagram_keys.is_empty()
            && !self.active_diagram_keys.contains(&key)
            && result.is_ok()
        {
            if let Some(DiagramCacheEntry::Ready(old, _)) = self.diagram_cache.remove(&key) {
                self.diagram_cache_bytes = self.diagram_cache_bytes.saturating_sub(old.rgba.len());
            } else {
                self.diagram_cache.remove(&key);
            }
            return;
        }
        if let Some(DiagramCacheEntry::Ready(old, _)) = self.diagram_cache.remove(&key) {
            self.diagram_cache_bytes = self.diagram_cache_bytes.saturating_sub(old.rgba.len());
        }
        let incoming_bytes = match &result {
            Ok((bmp, _)) => bmp.rgba.len(),
            Err(_) => 0,
        };
        if self.diagram_cache.len() >= MAX_DIAGRAM_CACHE
            || self.diagram_cache_bytes.saturating_add(incoming_bytes) > MAX_DIAGRAM_CACHE_BYTES
        {
            let stale: Vec<u64> = self
                .diagram_cache
                .keys()
                .copied()
                .filter(|k| !self.active_diagram_keys.contains(k) && *k != key)
                .collect();
            for sk in stale {
                if let Some(DiagramCacheEntry::Ready(old, _)) = self.diagram_cache.remove(&sk) {
                    self.diagram_cache_bytes =
                        self.diagram_cache_bytes.saturating_sub(old.rgba.len());
                } else {
                    self.diagram_cache.remove(&sk);
                }
            }
            if self.diagram_cache.len() >= MAX_DIAGRAM_CACHE
                || self.diagram_cache_bytes.saturating_add(incoming_bytes) > MAX_DIAGRAM_CACHE_BYTES
            {
                self.diagram_cache.clear();
                self.diagram_cache_bytes = 0;
            }
        }
        match result {
            Ok((bmp, prefer_light)) => {
                self.diagram_cache_bytes = self.diagram_cache_bytes.saturating_add(bmp.rgba.len());
                self.diagram_cache
                    .insert(key, DiagramCacheEntry::Ready(Arc::new(bmp), prefer_light));
            }
            Err(err) => {
                self.diagram_cache
                    .insert(key, DiagramCacheEntry::Error(err));
            }
        }
        self.diagram_rev = self.diagram_rev.wrapping_add(1);
        self.invalidate_layout();
    }

    /// 取出布局阶段收集到的待后台渲染图表请求（由 `App::paint` 立即派发）。
    pub fn take_pending_diagram_requests(&mut self) -> Vec<DiagramRenderRequest> {
        std::mem::take(&mut self.pending_diagram_requests)
    }

    /// 取出布局阶段收集到的待后台解码图片 URL 列表（由 `App::paint` 立即派发）。
    pub fn take_pending_image_requests(&mut self) -> Vec<String> {
        std::mem::take(&mut self.pending_image_requests)
    }

    /// 异步图片解码或重排撑高文档后通知宿主在下帧同步滚动容器高度。
    pub fn take_height_sync_needed(&mut self) -> bool {
        std::mem::take(&mut self.height_sync_needed)
    }

    /// 接收后台异步解码完成的图片位图并触发重绘。
    pub fn apply_decoded_image(&mut self, url: String, decoded: Option<(u32, u32, Vec<u8>)>) {
        self.image_cache
            .apply_decoded(url, decoded, &self.active_note_images);
        self.invalidate_layout();
    }

    /// 检查是否有已到期的图表编辑防抖项，若有则触发重新布局以派发渲染。
    pub fn flush_mature_diagram_debounces(&mut self) -> bool {
        let now = Instant::now();
        let has_mature = self.diagram_debounce.values().any(|(_, due)| now >= *due);
        if has_mature {
            self.invalidate_layout();
        }
        has_mature
    }

    /// 返回距离最近一次未到期图表防抖触发的剩余时间（供 `ui.request_repaint_after` 定时唤醒）。
    pub fn next_diagram_debounce_delay(&self) -> Option<Duration> {
        let now = Instant::now();
        self.diagram_debounce
            .values()
            .map(|(_, due)| due.saturating_duration_since(now))
            .min()
    }

    /// 同步公式编辑条里的草稿源码，供画布实时真排版预览（传 `None` 清除）。
    pub fn set_editing_equation_preview(&mut self, preview: Option<(Pos, String)>) {
        if self.editing_eq_preview != preview {
            self.editing_eq_preview = preview;
            self.invalidate_layout();
        }
    }

    fn eq_preview_hash(&self) -> u64 {
        let mut h = DefaultHasher::new();
        if let Some((pos, ref src)) = self.editing_eq_preview {
            true.hash(&mut h);
            pos.block.hash(&mut h);
            pos.offset.hash(&mut h);
            src.hash(&mut h);
        } else {
            false.hash(&mut h);
        }
        h.finish()
    }

    fn inline_img_caret_hash(&self) -> u64 {
        let mut h = DefaultHasher::new();
        if self.focused && !self.read_only {
            let head = self.session.core().sel.head;
            if let Some(blk) = self.session.core().block(head.block)
                && blk.text.text.contains("![")
            {
                let inside = find_inline_markdown_images(&blk.text.text)
                    .into_iter()
                    .any(|img| {
                        is_renderable_image_url(img.url, self.allow_remote_images)
                            && head.offset > img.byte_start
                            && head.offset < img.byte_end
                    });
                inside.hash(&mut h);
                if inside {
                    head.block.hash(&mut h);
                    head.offset.hash(&mut h);
                }
            } else {
                false.hash(&mut h);
            }
        } else {
            false.hash(&mut h);
        }
        h.finish()
    }

    fn force_src_hash(&self) -> u64 {
        let mut h = DefaultHasher::new();
        let mut ids: Vec<BlockId> = self.diagram_force_source.iter().copied().collect();
        ids.sort_by_key(|id| id.0);
        ids.hash(&mut h);
        h.finish()
    }

    fn active_diagram_block(&self) -> Option<BlockId> {
        let bid = self.session.current_block_id();
        let blk = self.session.core().block(bid)?;
        if let BlockKind::Code { lang, .. } = &blk.kind
            && detect_diagram_kind(lang).is_some()
        {
            Some(bid)
        } else {
            None
        }
    }

    pub fn sync_from_markdown(&mut self, note_id: Option<kejian_core::Id>, title: &str, md: &str) {
        self.sync_from_note(note_id, title, md, kejian_core::NoteFormat::Markdown);
    }

    pub fn sync_from_note(
        &mut self,
        note_id: Option<kejian_core::Id>,
        title: &str,
        body: &str,
        format: kejian_core::NoteFormat,
    ) {
        let switched_note = self.note_id != note_id;
        let external_update = !self.dirty && (self.last_synced_md != body || self.format != format);
        if !switched_note && !external_update {
            return;
        }
        self.session = RichEditorSession::from_note_body(body, title, format);
        self.note_id = note_id;
        self.format = format;
        self.dirty = false;
        self.last_synced_md = body.to_string();
        self.loaded_source_fingerprint = (note_id, Self::source_fingerprint(title, body, format));
        self.open_block_menu = None;
        self.open_block_menu_pos = None;
        self.open_lang_picker = None;
        self.hovered_lang_picker_idx = None;
        self.slash_selected_idx = 0;
        self.selected_image = None;
        self.hovered_image = None;
        self.resizing_image = None;
        self.dragging_block = None;
        self.dragging_slash_scrollbar = false;
        self.slash_dismissed_at = None;
        self.slash_scroll_top = 0;
        self.slash_wheel_accum = 0.0;
        self.selection_anchor_rect = None;
        self.hovered_block_menu_idx = None;
        self.hovered_bubble_idx = None;
        self.hovered_img_bar_idx = None;
        self.wikilink_selected_idx = 0;
        self.wikilink_scroll_top = 0;
        self.wikilink_wheel_accum = 0.0;
        self.wikilink_dismissed_at = None;
        self.consumed_wheel = false;
        self.editing_eq_preview = None;
        if switched_note {
            self.db_active_view.clear();
            self.db_parse_cache.clear();
            self.db_view_rev = self.db_view_rev.wrapping_add(1);
            self.diagram_last_ready.clear();
            self.diagram_debounce.clear();
            self.active_diagram_keys.clear();
            self.diagram_force_source.clear();
            self.highlight_cache.clear();
            self.pending_diagram_requests.clear();
            for unsent in self.pending_image_requests.drain(..) {
                self.image_cache.remove_if_pending(&unsent);
            }
            self.active_note_images.clear();
            self.last_synced_height = 0.0;
            self.height_sync_needed = false;
        }
        self.hovered_widget_key = 0;
        self.find_matches_cache.0 = u64::MAX;
        self.find_matches_cache.2.clear();
        self.pending_caret_scroll = false;
        self.last_slash_query.clear();
        self.last_wikilink_query.clear();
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

    pub fn to_docxml(&self) -> String {
        self.session.to_docxml()
    }

    pub fn content_height(&self) -> f32 {
        self.total_height.max(MIN_CANVAS_H)
    }

    pub fn has_text_selection(&self) -> bool {
        self.session.has_selection()
    }

    pub fn is_focused(&self) -> bool {
        self.focused
    }

    /// 计算确定性画布绘制版本号（供 `custom_area.revision(...)` 跳过静止帧全量重绘）。
    pub fn paint_rev(&self, dark: bool) -> u64 {
        let mut h = DefaultHasher::new();
        self.note_id.hash(&mut h);
        self.loaded_source_fingerprint.hash(&mut h);
        self.layout_rev.hash(&mut h);
        self.session.revision().hash(&mut h);
        let sel = self.session.core().sel;
        sel.anchor.block.hash(&mut h);
        sel.anchor.offset.hash(&mut h);
        sel.head.block.hash(&mut h);
        sel.head.offset.hash(&mut h);
        self.focused.hash(&mut h);
        self.read_only.hash(&mut h);
        dark.hash(&mut h);
        (self.last_canvas_w.round() as i32).hash(&mut h);
        (self.visible_viewport.0.round() as i32).hash(&mut h);
        (self.visible_viewport.1.round() as i32).hash(&mut h);
        self.hovered_block.hash(&mut h);
        self.hovered_image.hash(&mut h);
        self.hovered_block_menu_idx.hash(&mut h);
        self.hovered_lang_picker_idx.hash(&mut h);
        self.hovered_bubble_idx.hash(&mut h);
        self.hovered_img_bar_idx.hash(&mut h);
        self.hovered_widget_key.hash(&mut h);
        self.open_block_menu.hash(&mut h);
        self.open_block_menu_pos
            .map(|(x, y)| (x.round() as i32, y.round() as i32))
            .hash(&mut h);
        if let Some(lp) = &self.open_lang_picker {
            true.hash(&mut h);
            lp.block_id.hash(&mut h);
            (lp.anchor_x.round() as i32).hash(&mut h);
            (lp.anchor_top.round() as i32).hash(&mut h);
            (lp.anchor_bottom.round() as i32).hash(&mut h);
            lp.query.hash(&mut h);
            lp.selected_idx.hash(&mut h);
            lp.scroll_top.hash(&mut h);
        } else {
            false.hash(&mut h);
        }
        self.selected_image.hash(&mut h);
        self.slash_selected_idx.hash(&mut h);
        self.slash_scroll_top.hash(&mut h);
        self.slash_dismissed_at.hash(&mut h);
        self.wikilink_selected_idx.hash(&mut h);
        self.wikilink_scroll_top.hash(&mut h);
        self.wikilink_dismissed_at.hash(&mut h);
        self.find_query.hash(&mut h);
        self.find_active_idx.hash(&mut h);
        self.preedit.hash(&mut h);
        self.preedit_cursor.hash(&mut h);
        self.db_view_rev.hash(&mut h);
        self.diagram_rev.hash(&mut h);
        self.last_dpr_tenths.hash(&mut h);
        self.eq_preview_hash().hash(&mut h);
        self.inline_img_caret_hash().hash(&mut h);
        self.allow_remote_images.hash(&mut h);
        self.active_diagram_block().hash(&mut h);
        self.force_src_hash().hash(&mut h);
        self.layout_dirty.hash(&mut h);
        self.dragging_block.is_some().hash(&mut h);
        self.resizing_image.is_some().hash(&mut h);
        h.finish()
    }

    /// 按 `(session.revision(), query)` 缓存全文查找命中列表，避免每帧重复扫描文档。
    pub fn cached_find_matches(&mut self, query: &str) -> &[(BlockId, usize, usize)] {
        let rev = self.session.revision();
        let trimmed = query.trim();
        if self.find_matches_cache.0 != rev || self.find_matches_cache.1 != trimmed {
            self.find_matches_cache.0 = rev;
            self.find_matches_cache.1.clear();
            self.find_matches_cache.1.push_str(trimmed);
            self.find_matches_cache.2 = if trimmed.is_empty() {
                Vec::new()
            } else {
                self.session.find_matches(trimmed)
            };
        }
        &self.find_matches_cache.2
    }

    pub fn set_visible_viewport(&mut self, top: f32, bottom: f32) {
        let t = top.max(0.0);
        let b = bottom.max(t + 80.0);
        self.visible_viewport = (t, b);
    }

    pub fn consumed_wheel_this_frame(&self) -> bool {
        self.consumed_wheel
    }

    #[cfg(any(test, debug_assertions))]
    pub fn slash_scroll_top(&self) -> usize {
        self.slash_scroll_top
    }

    #[cfg(any(test, debug_assertions))]
    pub fn slash_vis_rows(&self) -> usize {
        self.last_slash_vis_rows
    }

    #[cfg(any(test, debug_assertions))]
    pub fn caret_rect(&self) -> Option<Rect> {
        self.caret_rect
    }

    #[cfg(any(test, debug_assertions))]
    pub fn db_hit_rect(&self, block_id: BlockId, label_kind: &str) -> Option<Rect> {
        let layout = self.layout_cache.as_ref()?;
        layout.db_hits.iter().find_map(|h| {
            if h.block_id != block_id {
                return None;
            }
            let ok = match (label_kind, &h.action) {
                ("kanban", DbAction::SwitchView(1)) => true,
                ("grid", DbAction::SwitchView(0)) => true,
                ("add_row", DbAction::AddRow) => true,
                ("checkbox", DbAction::ToggleCheckbox(_, _)) => true,
                ("select", DbAction::CycleSelect(_, _)) => true,
                ("inspector", DbAction::OpenInspector) => true,
                _ => false,
            };
            ok.then_some(h.rect)
        })
    }

    fn anchor_rect_for_pos(&self, pos: Pos) -> Rect {
        if let Some(layout) = &self.layout_cache {
            if let Some(line) = layout.lines.iter().find(|l| {
                l.block_id == pos.block && pos.offset >= l.byte_start && pos.offset <= l.byte_end
            }) {
                return Rect::new(line.x_for_offset(pos.offset), line.y, 1.5, line.h);
            }
            if let Some(line) = layout.lines.iter().find(|l| l.block_id == pos.block) {
                return Rect::new(line.x_for_offset(pos.offset), line.y, 1.5, line.h);
            }
        }
        self.caret_rect
            .unwrap_or(Rect::new(GUTTER_W + 4.0, 48.0, 1.5, 22.0))
    }

    pub fn slash_menu_visible(&self) -> bool {
        match self.session.slash_query() {
            Some((bid, slash_at, _)) => self.slash_dismissed_at != Some((bid, slash_at)),
            None => false,
        }
    }

    pub fn dismiss_popovers(&mut self) {
        if self.open_block_menu.take().is_some() {
            self.open_block_menu_pos = None;
            self.invalidate_layout();
        }
        if self.open_lang_picker.take().is_some() {
            self.hovered_lang_picker_idx = None;
        }
        if let Some((bid, slash_at, _)) = self.session.slash_query() {
            self.slash_dismissed_at = Some((bid, slash_at));
        }
        if let Some((bid, open_at, _)) = self.session.wikilink_query() {
            self.wikilink_dismissed_at = Some((bid, open_at));
        }
        self.selected_image = None;
        self.resizing_image = None;
        self.hovered_block_menu_idx = None;
        self.hovered_bubble_idx = None;
        self.hovered_img_bar_idx = None;
    }

    pub fn has_active_popover(&self) -> bool {
        self.open_lang_picker.is_some()
            || self.open_block_menu.is_some()
            || self.slash_menu_visible()
            || self.wikilink_menu_visible()
            || self.selected_image.is_some()
            || self.resizing_image.is_some()
    }

    pub fn set_wikilink_candidates(&mut self, items: Vec<(kejian_core::Id, String)>) {
        let prepared: Vec<(kejian_core::Id, String, String)> = items
            .into_iter()
            .map(|(id, title)| {
                let lower = title.to_lowercase();
                (id, title, lower)
            })
            .collect();
        self.wikilink_candidates = Arc::new(prepared);
        self.wikilink_candidates_rev = self.wikilink_candidates_rev.wrapping_add(1).max(1);
        self.wikilink_spellings_cache.borrow_mut().0 = u64::MAX;
        self.wikilink_filter_cache.borrow_mut().0 = u64::MAX;
    }

    pub fn set_wikilink_candidates_shared(
        &mut self,
        rev: u64,
        items: Arc<Vec<(kejian_core::Id, String, String)>>,
    ) {
        self.wikilink_candidates = items;
        self.wikilink_candidates_rev = rev;
        self.wikilink_spellings_cache.borrow_mut().0 = u64::MAX;
        self.wikilink_filter_cache.borrow_mut().0 = u64::MAX;
    }

    pub fn wikilink_menu_visible(&self) -> bool {
        match self.session.wikilink_query() {
            Some((bid, open_at, _)) => self.wikilink_dismissed_at != Some((bid, open_at)),
            None => false,
        }
    }

    pub fn wikilink_overlay_card(&self) -> Option<Rect> {
        self.compute_wikilink_overlay(self.last_canvas_w)
            .map(|g| g.card)
    }

    pub fn wikilink_overlay_item_rect(&self, idx: usize) -> Option<Rect> {
        let g = self.compute_wikilink_overlay(self.last_canvas_w)?;
        g.items.into_iter().find(|it| it.abs_idx == idx).map(|it| it.rect)
    }

    pub fn set_find_highlight(&mut self, query: &str, active_idx: usize) {
        self.find_query = query.trim().to_string();
        self.find_active_idx = active_idx;
    }

    /// 聚焦指定块（若所在标题折叠则自动展开）并返回画布局部 Y 偏移供滚动定位。
    pub fn focus_block_y(&mut self, block_id: BlockId) -> Option<f32> {
        self.unfold_ancestors_of(block_id);
        self.session.set_caret(Pos::new(block_id, 0));
        self.focused = true;
        self.layout_cache
            .as_ref()?
            .blocks
            .iter()
            .find(|b| b.block_id == block_id)
            .map(|b| b.y)
    }

    /// 精确聚焦指定块内 `byte_offset` 所在行（用于文内查找在长代码块/长段落中精准滚屏并落位光标）。
    pub fn focus_match_y(&mut self, block_id: BlockId, byte_offset: usize) -> Option<f32> {
        self.unfold_ancestors_of(block_id);
        let max_len = self.session.core().len_of(block_id);
        let mut off = byte_offset.min(max_len);
        if let Some(b) = self.session.core().block(block_id) {
            while off > 0 && !b.text.text.is_char_boundary(off) {
                off -= 1;
            }
        }
        let pos = Pos::new(block_id, off);
        self.session.set_caret(pos);
        self.focused = true;
        let layout = self.layout_cache.as_ref()?;
        if let Some(li) = layout.line_index_for_pos(pos) {
            return Some(layout.lines[li].y);
        }
        layout
            .blocks
            .iter()
            .find(|b| b.block_id == block_id)
            .map(|b| b.y)
    }

    fn unfold_ancestors_of(&mut self, block_id: BlockId) {
        let doc_blocks = self.session.doc().blocks.clone();
        let mut to_unfold = Vec::new();
        let mut folded_level: Option<u8> = None;
        let mut folded_id: Option<BlockId> = None;
        for b in &doc_blocks {
            if let BlockKind::Heading { level, .. } = b.kind {
                if let Some(fl) = folded_level
                    && level <= fl
                {
                    folded_level = None;
                    folded_id = None;
                }
                if b.id == block_id {
                    break;
                }
                if b.folded && folded_level.is_none() {
                    folded_level = Some(level);
                    folded_id = Some(b.id);
                }
            } else if b.id == block_id {
                if let Some(fid) = folded_id {
                    to_unfold.push(fid);
                }
                break;
            }
        }
        for fid in to_unfold {
            self.session.toggle_fold(fid);
            self.invalidate_layout();
        }
    }

    pub fn selected_image_rect(&self) -> Option<Rect> {
        let sid = self.selected_image?;
        self.image_rect_of(sid)
    }

    pub fn image_rect_of(&self, block_id: BlockId) -> Option<Rect> {
        self.layout_cache
            .as_ref()?
            .images
            .iter()
            .find(|img| img.block_id == block_id)
            .map(|img| img.box_rect)
    }

    pub fn first_line_x_of(&self, block_id: BlockId) -> Option<f32> {
        self.layout_cache
            .as_ref()?
            .lines
            .iter()
            .find(|l| l.block_id == block_id)
            .map(|l| l.x)
    }

    pub fn image_right_handle_rect(&self, block_id: BlockId) -> Option<Rect> {
        self.layout_cache
            .as_ref()?
            .images
            .iter()
            .find(|img| img.block_id == block_id)
            .map(|img| img.right_handle)
    }

    pub fn image_toolbar_button_rect(&self, idx: usize) -> Option<Rect> {
        let bar = self.compute_image_toolbar_overlay(self.last_canvas_w)?;
        bar.buttons.get(idx).map(|b| b.rect)
    }

    /// 供无头测试注入内存 RGBA 图片（无需触碰用户目录）。
    #[cfg(any(test, debug_assertions))]
    pub fn seed_test_image(&mut self, url: &str, width: u32, height: u32, rgba: Vec<u8>) {
        self.image_cache.insert_rgba(url, width, height, rgba);
        self.invalidate_layout();
    }

    /// 供无头测试通过生产 `decode_image_bytes` 解码真实图片字节（如 WebP）并写入缓存。
    #[cfg(any(test, debug_assertions))]
    pub fn seed_test_image_bytes(
        &mut self,
        url: &str,
        bytes: &[u8],
        ext_hint: Option<&str>,
    ) -> Result<(u32, u32), String> {
        let img = decode_image_bytes(bytes, ext_hint)?;
        let dims = (img.width, img.height);
        self.image_cache
            .insert_rgba(url, img.width, img.height, img.rgba);
        self.invalidate_layout();
        Ok(dims)
    }

    #[cfg(any(test, debug_assertions))]
    pub fn inline_image_rects(&self) -> Vec<(String, Rect)> {
        let Some(layout) = &self.layout_cache else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for line in &layout.lines {
            for seg in &line.segments {
                if let Some(ref img) = seg.inline_image {
                    out.push((
                        img.url.clone(),
                        Rect::new(seg.x, line.baseline - img.baseline_y, img.w, img.h),
                    ));
                }
            }
        }
        out
    }

    #[cfg(any(test, debug_assertions))]
    pub fn image_decor_rects(&self) -> Vec<(String, Option<Rect>)> {
        let Some(layout) = &self.layout_cache else {
            return Vec::new();
        };
        layout
            .decors
            .iter()
            .filter_map(|d| match d {
                DrawDecor::ImageItem { url, img_rect, .. } => Some((url.clone(), *img_rect)),
                _ => None,
            })
            .collect()
    }

    pub fn slash_overlay_card(&self) -> Option<Rect> {
        self.compute_slash_overlay(self.last_canvas_w)
            .map(|g| g.card)
    }

    pub fn slash_overlay_item_rect(&self, idx: usize) -> Option<Rect> {
        let g = self.compute_slash_overlay(self.last_canvas_w)?;
        g.items.into_iter().find(|it| it.abs_idx == idx).map(|it| it.rect)
    }

    pub fn paste_plain_text(&mut self, text: &str) {
        if self.read_only || text.is_empty() {
            return;
        }
        self.desired_x = None;
        self.session.paste_text(text);
        self.dirty = true;
        self.slash_selected_idx = 0;
        self.invalidate_layout();
    }

    #[cfg(any(test, debug_assertions))]
    pub fn block_menu_card(&self) -> Option<Rect> {
        self.compute_block_menu_overlay(self.last_canvas_w)
            .map(|g| g.card)
    }

    #[cfg(any(test, debug_assertions))]
    pub fn block_menu_button_rect(&self, label: &str) -> Option<Rect> {
        let g = self.compute_block_menu_overlay(self.last_canvas_w)?;
        g.buttons
            .into_iter()
            .find(|b| b.label == label)
            .map(|b| b.rect)
    }

    #[cfg(any(test, debug_assertions))]
    pub fn code_lang_badge_rect(&self, block_id: BlockId) -> Option<Rect> {
        self.layout_cache.as_ref()?.code_actions.iter().find_map(|c| match c.action {
            CodeHitAction::OpenLangMenu(bid, _, _, _) if bid == block_id => Some(c.rect),
            _ => None,
        })
    }

    #[cfg(any(test, debug_assertions))]
    pub fn lang_picker_visible(&self) -> bool {
        self.open_lang_picker.is_some()
    }

    #[cfg(any(test, debug_assertions))]
    pub fn lang_picker_query(&self) -> Option<&str> {
        self.open_lang_picker.as_ref().map(|p| p.query.as_str())
    }

    #[cfg(any(test, debug_assertions))]
    pub fn equation_hit_rect(&self, pos: Pos) -> Option<Rect> {
        self.layout_cache
            .as_ref()?
            .equations
            .iter()
            .find(|e| e.pos == pos)
            .map(|e| e.rect)
    }

    #[cfg(any(test, debug_assertions))]
    pub fn last_screen_rect(&self) -> Option<Rect> {
        self.last_screen_rect
    }

    fn detect_lang_for_block(&self, bid: BlockId) -> Option<String> {
        self.session.core().block(bid).and_then(|b| match &b.kind {
            BlockKind::Code { .. } => detect_code_lang(&b.text.text).map(str::to_string),
            _ => None,
        })
    }

    #[cfg(any(test, debug_assertions))]
    pub fn open_lang_picker_for_block(&mut self, block_id: BlockId) -> bool {
        let Some(r) = self.code_lang_badge_rect(block_id) else {
            return false;
        };
        let detected_lang = self.detect_lang_for_block(block_id);
        self.open_block_menu = None;
        self.open_block_menu_pos = None;
        self.open_lang_picker = Some(CodeLangPickerState {
            block_id,
            anchor_x: r.x,
            anchor_top: r.y,
            anchor_bottom: r.bottom(),
            query: String::new(),
            detected_lang,
            selected_idx: 0,
            scroll_top: 0,
            wheel_accum: 0.0,
            last_vis_rows: LANG_PICKER_MAX_VISIBLE,
            dragging_scrollbar: false,
        });
        self.hovered_lang_picker_idx = None;
        true
    }

    pub fn insert_uploaded_image(&mut self, url: &str, caption: Option<&str>) {
        self.session.insert_image(url, caption);
        self.dirty = true;
        self.invalidate_layout();
    }

    pub fn invalidate_layout(&mut self) {
        self.layout_dirty = true;
        self.layout_rev = self.layout_rev.wrapping_add(1).max(1);
        self.layout_key = None;
    }

    pub fn handle_ui(&mut self, ui: &mut Ui<'_>, resp: &Response) -> Vec<CanvasAction> {
        let mut actions = Vec::new();
        self.focused = resp.focused();

        let rect = resp.rect();
        #[cfg(any(test, debug_assertions))]
        {
            self.last_screen_rect = Some(rect);
        }
        if rect.w > 1.0 {
            self.last_canvas_w = rect.w;
        }
        self.consumed_wheel = false;
        let local_ptr = ui.pointer().map(|(mx, my)| (mx - rect.x, my - rect.y));
        let pointer_moved = self.last_hover_ptr != local_ptr;
        self.last_hover_ptr = local_ptr;
        self.pointer_local = if resp.hovered() || resp.pressed() {
            local_ptr
        } else {
            None
        };
        let scroll_dy = ui.input().scroll;

        // 浮层悬停命中与光标 shapes（优先于正文命中）
        let mut hover_interactive = false;
        let mut hover_cursor: Option<CursorIcon> = None;
        self.hovered_block_menu_idx = None;
        self.hovered_block_menu_idx = None;
        self.hovered_lang_picker_idx = None;
        self.hovered_bubble_idx = None;
        self.hovered_img_bar_idx = None;
        self.hovered_image = None;
        let mut next_widget_key: u64 = 0;
        if let Some(drag) = self.resizing_image {
            hover_cursor = Some(match drag.side {
                ImageHandleSide::Corner => CursorIcon::ResizeNwse,
                ImageHandleSide::Left | ImageHandleSide::Right => CursorIcon::ResizeHorizontal,
            });
            ui.set_cursor(hover_cursor.unwrap());
        } else if resp.hovered()
            && let Some((px, py)) = local_ptr
        {
            let mut over_overlay = false;
            if let Some(lp) = self.compute_lang_picker_overlay(self.last_canvas_w) {
                if let Some(picker) = self.open_lang_picker.as_mut() {
                    picker.last_vis_rows = lp.vis_rows.max(1);
                }
                if lp.card.contains(px, py) {
                    over_overlay = true;
                    hover_interactive = true;
                    if scroll_dy.abs() > 0.01 {
                        self.consumed_wheel = true;
                        if lp.total_count > lp.vis_rows
                            && let Some(picker) = self.open_lang_picker.as_mut()
                        {
                            picker.wheel_accum += scroll_dy;
                            let max_top = lp.total_count.saturating_sub(lp.vis_rows);
                            while picker.wheel_accum >= LANG_PICKER_ROW_H {
                                picker.scroll_top = (picker.scroll_top + 1).min(max_top);
                                picker.wheel_accum -= LANG_PICKER_ROW_H;
                            }
                            while picker.wheel_accum <= -LANG_PICKER_ROW_H {
                                picker.scroll_top = picker.scroll_top.saturating_sub(1);
                                picker.wheel_accum += LANG_PICKER_ROW_H;
                            }
                        }
                    }
                    if let Some(item) = lp.items.iter().find(|it| it.rect.contains(px, py)) {
                        self.hovered_lang_picker_idx = Some(item.abs_idx);
                        if pointer_moved
                            && let Some(picker) = self.open_lang_picker.as_mut()
                        {
                            picker.selected_idx = item.abs_idx;
                        }
                        next_widget_key = 0x70_0000 + item.abs_idx as u64;
                    }
                }
            } else if let Some(slash) = self.compute_slash_overlay(self.last_canvas_w) {
                self.last_slash_vis_rows = slash.vis_rows.max(1);
                if slash.card.contains(px, py) {
                    over_overlay = true;
                    if scroll_dy.abs() > 0.01 && slash.total_count > slash.vis_rows {
                        self.consumed_wheel = true;
                        self.slash_wheel_accum += scroll_dy;
                        let max_top = slash.total_count.saturating_sub(slash.vis_rows);
                        while self.slash_wheel_accum >= SLASH_ROW_H {
                            self.slash_scroll_top = (self.slash_scroll_top + 1).min(max_top);
                            self.slash_wheel_accum -= SLASH_ROW_H;
                        }
                        while self.slash_wheel_accum <= -SLASH_ROW_H {
                            self.slash_scroll_top = self.slash_scroll_top.saturating_sub(1);
                            self.slash_wheel_accum += SLASH_ROW_H;
                        }
                    } else if scroll_dy.abs() > 0.01 {
                        self.consumed_wheel = true;
                    }
                    if let Some(item) = slash.items.iter().find(|it| it.rect.contains(px, py)) {
                        if pointer_moved {
                            self.slash_selected_idx = item.abs_idx;
                        }
                        next_widget_key = 0x10_0000 + item.abs_idx as u64;
                        hover_interactive = true;
                    }
                }
            } else if let Some(wl) = self.compute_wikilink_overlay(self.last_canvas_w) {
                self.last_wikilink_vis_rows = wl.vis_rows.max(1);
                if wl.card.contains(px, py) {
                    over_overlay = true;
                    if scroll_dy.abs() > 0.01 {
                        self.consumed_wheel = true;
                        if wl.total_count > wl.vis_rows {
                            self.wikilink_wheel_accum += scroll_dy;
                            let max_top = wl.total_count.saturating_sub(wl.vis_rows);
                            while self.wikilink_wheel_accum >= SLASH_ROW_H {
                                self.wikilink_scroll_top = (self.wikilink_scroll_top + 1).min(max_top);
                                self.wikilink_wheel_accum -= SLASH_ROW_H;
                            }
                            while self.wikilink_wheel_accum <= -SLASH_ROW_H {
                                self.wikilink_scroll_top = self.wikilink_scroll_top.saturating_sub(1);
                                self.wikilink_wheel_accum += SLASH_ROW_H;
                            }
                        }
                    }
                    if let Some(item) = wl.items.iter().find(|it| it.rect.contains(px, py)) {
                        if pointer_moved {
                            self.wikilink_selected_idx = item.abs_idx;
                        }
                        next_widget_key = 0x20_0000 + item.abs_idx as u64;
                        hover_interactive = true;
                    }
                }
            } else if let Some(bmenu) = self.compute_block_menu_overlay(self.last_canvas_w) {
                if let Some((idx, _)) = bmenu
                    .buttons
                    .iter()
                    .enumerate()
                    .find(|(_, b)| b.rect.contains(px, py))
                {
                    self.hovered_block_menu_idx = Some(idx);
                    hover_interactive = true;
                    over_overlay = true;
                } else if bmenu.card.contains(px, py) {
                    over_overlay = true;
                }
            } else if let Some(ibar) = self.compute_image_toolbar_overlay(self.last_canvas_w)
                && let Some((idx, _)) = ibar
                    .buttons
                    .iter()
                    .enumerate()
                    .find(|(_, b)| b.rect.contains(px, py))
            {
                self.hovered_img_bar_idx = Some(idx);
                hover_interactive = true;
                over_overlay = true;
            } else if let Some(ibar) = self.compute_image_toolbar_overlay(self.last_canvas_w)
                && ibar.card.contains(px, py)
            {
                over_overlay = true;
            } else if let Some(bubble) = self.compute_selection_bubble(self.last_canvas_w) {
                if let Some((idx, _)) = bubble
                    .buttons
                    .iter()
                    .enumerate()
                    .find(|(_, b)| b.rect.contains(px, py))
                {
                    self.hovered_bubble_idx = Some(idx);
                    hover_interactive = true;
                    over_overlay = true;
                } else if bubble.card.contains(px, py) {
                    over_overlay = true;
                }
            }

            if !over_overlay && let Some(layout) = &self.layout_cache {
                if let Some(img) = layout.images.iter().rev().find(|im| {
                    im.corner_handle.contains(px, py)
                        || im.right_handle.contains(px, py)
                        || im.left_handle.contains(px, py)
                        || im.box_rect.contains(px, py)
                }) {
                    self.hovered_image = Some(img.block_id);
                    if img.corner_handle.contains(px, py) {
                        hover_cursor = Some(CursorIcon::ResizeNwse);
                        hover_interactive = true;
                    } else if img.right_handle.contains(px, py)
                        || img.left_handle.contains(px, py)
                    {
                        hover_cursor = Some(CursorIcon::ResizeHorizontal);
                        hover_interactive = true;
                    } else {
                        hover_cursor = Some(CursorIcon::Pointer);
                        hover_interactive = true;
                    }
                }
                self.hovered_block = layout.hit_block_at(px, py).map(|b| b.block_id);
                if hover_cursor.is_none() {
                    let db_hov = layout
                        .db_hits
                        .iter()
                        .position(|d| d.rect.contains(px, py));
                    let toc_hov = layout.tocs.iter().position(|t| t.rect.contains(px, py));
                    let eq_hov = layout
                        .equations
                        .iter()
                        .position(|eq| eq.rect.contains(px, py));
                    let code_hov = layout
                        .code_actions
                        .iter()
                        .position(|ca| ca.rect.contains(px, py));
                    if let Some(i) = db_hov {
                        next_widget_key = 0x30_0000 + i as u64;
                    } else if let Some(i) = toc_hov {
                        next_widget_key = 0x40_0000 + i as u64;
                    } else if let Some(i) = eq_hov {
                        next_widget_key = 0x50_0000 + i as u64;
                    } else if let Some(i) = code_hov {
                        next_widget_key = 0x60_0000 + i as u64;
                    }
                    hover_interactive = layout.blocks.iter().any(|b| {
                        b.gutter_rect.contains(px, py)
                            || b.fold_rect.is_some_and(|r| r.contains(px, py))
                            || b.checkbox_rect.is_some_and(|r| r.contains(px, py))
                            || b.timer_rect.is_some_and(|r| r.contains(px, py))
                    }) || layout.wikilinks.iter().any(|w| w.rect.contains(px, py))
                        || layout.links.iter().any(|l| {
                            l.rect.contains(px, py)
                                && (l.url.starts_with("/storage/local/") || self.read_only)
                        })
                        || eq_hov.is_some()
                        || code_hov.is_some()
                        || toc_hov.is_some()
                        || db_hov.is_some()
                        || layout.decors.iter().any(|d| {
                            matches!(d, DrawDecor::FoldBadge { rect: r, .. } if r.contains(px, py))
                        });
                }
            } else if over_overlay {
                self.hovered_block = None;
            }
            ui.set_cursor(hover_cursor.unwrap_or(if hover_interactive {
                CursorIcon::Pointer
            } else {
                CursorIcon::Text
            }));
        } else if !resp.pressed() {
            self.hovered_block = None;
        }
        self.hovered_widget_key = next_widget_key;

        if scroll_dy.abs() > 0.01 && !self.consumed_wheel {
            self.pending_caret_scroll = false;
        }

        // 1. 指针点击、拖拽选区与图片缩放手柄拖拽
        if resp.pressed() {
            if !self.pointer_down {
                self.pointer_down = true;
                self.dragging_selection = false;
                self.desired_x = None;
                if let Some((px, py)) = local_ptr {
                    self.handle_pointer_press(px, py, ui.input().command, &mut actions);
                }
            } else if let Some(mut drag) = self.resizing_image
                && let Some((px, _py)) = local_ptr
            {
                let dx = px - drag.start_x;
                let signed_dx = match drag.side {
                    ImageHandleSide::Left => -dx,
                    ImageHandleSide::Right | ImageHandleSide::Corner => dx,
                };
                let max_w = drag.avail_w.max(MIN_IMG_WIDTH);
                let next_w = (drag.start_w + signed_dx).clamp(MIN_IMG_WIDTH, max_w).round();
                if self.session.image_width_of(drag.block_id) != Some(next_w)
                    && self.session.set_image_width(drag.block_id, Some(next_w))
                {
                    drag.changed = true;
                    self.dirty = true;
                    self.invalidate_layout();
                }
                self.resizing_image = Some(drag);
            } else if self
                .open_lang_picker
                .as_ref()
                .is_some_and(|p| p.dragging_scrollbar)
                && let Some((_px, py)) = local_ptr
                && let Some(lp) = self.compute_lang_picker_overlay(self.last_canvas_w)
                && let Some(track) = lp.scrollbar_track
                && let Some(picker) = self.open_lang_picker.as_mut()
            {
                let max_top = lp.total_count.saturating_sub(lp.vis_rows);
                let t = ((py - track.y) / track.h.max(1.0)).clamp(0.0, 1.0);
                picker.scroll_top = (t * max_top as f32).round() as usize;
            } else if self.dragging_slash_scrollbar
                && let Some((_px, py)) = local_ptr
                && let Some(slash) = self.compute_slash_overlay(self.last_canvas_w)
                && let Some(track) = slash.scrollbar_track
            {
                let max_top = slash.total_count.saturating_sub(slash.vis_rows);
                let t = ((py - track.y) / track.h.max(1.0)).clamp(0.0, 1.0);
                self.slash_scroll_top = (t * max_top as f32).round() as usize;
            } else if let Some(mut drag) = self.dragging_block
                && let Some((_px, py)) = local_ptr
            {
                if (py - drag.start_y).abs() > 5.0 {
                    drag.active = true;
                    self.open_block_menu = None;
                }
                if drag.active
                    && let Some(layout) = &self.layout_cache
                {
                    let mut best: Option<(f32, BlockId, bool, f32)> = None;
                    for b in &layout.blocks {
                        if b.block_id == drag.source_id {
                            continue;
                        }
                        let dist = if py < b.y {
                            b.y - py
                        } else if py > b.y + b.h {
                            py - (b.y + b.h)
                        } else {
                            0.0
                        };
                        let after = py > b.y + b.h * 0.5;
                        let line_y = if after { b.y + b.h + 2.0 } else { b.y - 2.0 };
                        if best.is_none_or(|(bd, _, _, _)| dist < bd) {
                            best = Some((dist, b.block_id, after, line_y));
                        }
                    }
                    drag.target = best.map(|(_, tid, after, ly)| (tid, after, ly));
                }
                self.dragging_block = Some(drag);
            } else if self.dragging_selection
                && let Some((px, py)) = local_ptr
                && let Some(pos) = self.layout_cache.as_ref().and_then(|l| l.hit_pos(px, py))
            {
                self.session.extend_selection_to(pos);
            }
        } else {
            if let Some(drag) = self.dragging_block.take() {
                if drag.active {
                    if let Some((tid, after, _)) = drag.target
                        && self.session.move_block_to(drag.source_id, tid, after)
                    {
                        self.dirty = true;
                        self.desired_x = None;
                        self.invalidate_layout();
                        actions.push(CanvasAction::DocumentEdited);
                    }
                } else if self.open_block_menu == Some(drag.source_id) {
                    self.open_block_menu = None;
                } else {
                    self.open_block_menu = Some(drag.source_id);
                    actions.push(CanvasAction::OpenBlockMenu {
                        block_id: drag.source_id,
                    });
                }
            }
            if let Some(drag) = self.resizing_image.take()
                && drag.changed
            {
                self.dirty = true;
                self.invalidate_layout();
                actions.push(CanvasAction::DocumentEdited);
            }
            self.pointer_down = false;
            self.dragging_selection = false;
            self.dragging_slash_scrollbar = false;
            if let Some(picker) = self.open_lang_picker.as_mut() {
                picker.dragging_scrollbar = false;
            }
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

        // 3. 右键打开块快捷菜单（精准锚定在鼠标指针处）
        if !self.read_only
            && resp.secondary_clicked()
            && let Some((px, py)) = local_ptr
        {
            let hit_info = self.layout_cache.as_ref().and_then(|l| {
                let pos = l.hit_pos(px, py);
                let bid = l
                    .hit_block_at(px, py)
                    .map(|b| b.block_id)
                    .or_else(|| pos.map(|p| p.block));
                bid.map(|b| (b, pos))
            });
            if let Some((bid, pos_opt)) = hit_info {
                if !self.has_text_selection()
                    && let Some(pos) = pos_opt
                {
                    self.session.set_caret(pos);
                }
                self.open_block_menu = Some(bid);
                self.open_block_menu_pos = Some((px, py));
                actions.push(CanvasAction::OpenBlockMenu { block_id: bid });
            }
        }

        // 4. IME 输入、预编辑与图片粘贴（阅读模式下禁用变更）
        let ime_snapshot = if self.read_only {
            None
        } else {
            ui.ime_on(resp).map(|ime| {
                (
                    ime.text().to_string(),
                    ime.pasted(),
                    ime.preedit().to_string(),
                    ime.preedit_cursor().map(|r| (r.start, r.end)),
                )
            })
        };
        if let Some((text, pasted, preedit, preedit_cursor)) = ime_snapshot {
            if self.open_lang_picker.is_some() {
                if !text.is_empty()
                    && let Some(picker) = self.open_lang_picker.as_mut()
                {
                    let mut appended = false;
                    for ch in text.chars() {
                        if !ch.is_control() && picker.query.chars().count() < 32 {
                            picker.query.push(ch);
                            appended = true;
                        }
                        if pasted && ch == '\n' {
                            break;
                        }
                    }
                    if appended {
                        picker.selected_idx = 0;
                        picker.scroll_top = 0;
                        picker.wheel_accum = 0.0;
                    }
                }
            } else {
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
            }
        } else if !self.preedit.is_empty() || self.preedit_cursor.is_some() {
            self.preedit.clear();
            self.preedit_cursor = None;
            self.invalidate_layout();
        }

        // 5. 键盘快捷键与编辑命令（仅聚焦时处理）
        let prev_head = self.session.core().sel.head;
        let prev_rev = self.session.revision();
        let lang_picker_was_open = self.open_lang_picker.is_some();
        if resp.focused() {
            self.handle_keyboard(ui, resp, &mut actions);
        }

        // 若斜杠上下文变化或消失，清理 Esc 忽略记录并在查询词变更时重置滚动位置
        match self.session.slash_query() {
            Some((bid, slash_at, q)) => {
                if self.slash_dismissed_at.is_some_and(|d| d != (bid, slash_at)) {
                    self.slash_dismissed_at = None;
                    self.slash_scroll_top = 0;
                    self.slash_wheel_accum = 0.0;
                }
                if self.last_slash_query != q {
                    self.last_slash_query = q.clone();
                    self.slash_selected_idx = 0;
                    self.slash_scroll_top = 0;
                    self.slash_wheel_accum = 0.0;
                }
                let count = slash_items(&q).len();
                if count == 0 {
                    self.slash_selected_idx = 0;
                    self.slash_scroll_top = 0;
                } else {
                    if self.slash_selected_idx >= count {
                        self.slash_selected_idx = count - 1;
                    }
                    let vis = self.last_slash_vis_rows.clamp(1, SLASH_MAX_VISIBLE);
                    let max_top = count.saturating_sub(vis);
                    self.slash_scroll_top = self.slash_scroll_top.min(max_top);
                }
            }
            None => {
                self.slash_dismissed_at = None;
                self.slash_selected_idx = 0;
                self.slash_scroll_top = 0;
                self.slash_wheel_accum = 0.0;
                self.last_slash_query.clear();
            }
        }

        match self.session.wikilink_query() {
            Some((bid, open_at, q)) => {
                if self.wikilink_dismissed_at.is_some_and(|d| d != (bid, open_at)) {
                    self.wikilink_dismissed_at = None;
                    self.wikilink_scroll_top = 0;
                    self.wikilink_wheel_accum = 0.0;
                }
                if self.last_wikilink_query != q {
                    self.last_wikilink_query = q.clone();
                    self.wikilink_selected_idx = 0;
                    self.wikilink_scroll_top = 0;
                    self.wikilink_wheel_accum = 0.0;
                }
                let count = self.filtered_wikilink_items(&q).len();
                if count == 0 {
                    self.wikilink_selected_idx = 0;
                    self.wikilink_scroll_top = 0;
                } else {
                    if self.wikilink_selected_idx >= count {
                        self.wikilink_selected_idx = count - 1;
                    }
                    let vis = self.last_wikilink_vis_rows.clamp(1, SLASH_MAX_VISIBLE);
                    let max_top = count.saturating_sub(vis);
                    self.wikilink_scroll_top = self.wikilink_scroll_top.min(max_top);
                }
            }
            None => {
                self.wikilink_dismissed_at = None;
                self.wikilink_selected_idx = 0;
                self.wikilink_scroll_top = 0;
                self.wikilink_wheel_accum = 0.0;
                self.last_wikilink_query.clear();
            }
        }

        if resp.focused()
            && !lang_picker_was_open
            && (self.session.core().sel.head != prev_head || self.session.revision() != prev_rev)
        {
            self.pending_caret_scroll = true;
        }
        if self.pending_caret_scroll
            && !self.layout_dirty
            && let Some(layout) = &self.layout_cache
            && let Some(li) = layout.line_index_for_pos(self.session.core().sel.head)
        {
            let line = &layout.lines[li];
            actions.push(CanvasAction::EnsureCaretVisible {
                top: line.y,
                bottom: line.y + line.h,
            });
            self.pending_caret_scroll = false;
        }

        actions
    }

    fn sync_slash_scroll(&mut self, total_count: usize) {
        let vis = total_count.clamp(1, self.last_slash_vis_rows.clamp(1, SLASH_MAX_VISIBLE));
        if self.slash_selected_idx < self.slash_scroll_top {
            self.slash_scroll_top = self.slash_selected_idx;
        } else if self.slash_selected_idx >= self.slash_scroll_top + vis {
            self.slash_scroll_top = self.slash_selected_idx + 1 - vis;
        }
        let max_top = total_count.saturating_sub(vis);
        self.slash_scroll_top = self.slash_scroll_top.min(max_top);
    }

    fn sync_wikilink_scroll(&mut self, total_count: usize) {
        let vis = total_count.clamp(1, self.last_wikilink_vis_rows.clamp(1, SLASH_MAX_VISIBLE));
        if self.wikilink_selected_idx < self.wikilink_scroll_top {
            self.wikilink_scroll_top = self.wikilink_selected_idx;
        } else if self.wikilink_selected_idx >= self.wikilink_scroll_top + vis {
            self.wikilink_scroll_top = self.wikilink_selected_idx + 1 - vis;
        }
        let max_top = total_count.saturating_sub(vis);
        self.wikilink_scroll_top = self.wikilink_scroll_top.min(max_top);
    }

    fn handle_pointer_press(
        &mut self,
        px: f32,
        py: f32,
        link_mod: bool,
        actions: &mut Vec<CanvasAction>,
    ) {
        // 0. 浮层命中优先：代码语言下拉框 -> 斜杠下拉菜单 -> 块操作菜单 -> 选区格式气泡
        if let Some(lp) = self.compute_lang_picker_overlay(self.last_canvas_w) {
            if let Some(track) = lp.scrollbar_track
                && track.contains(px, py)
            {
                let max_top = lp.total_count.saturating_sub(lp.vis_rows);
                let t = ((py - track.y) / track.h.max(1.0)).clamp(0.0, 1.0);
                if let Some(picker) = self.open_lang_picker.as_mut() {
                    picker.scroll_top = (t * max_top as f32).round() as usize;
                    picker.dragging_scrollbar = true;
                }
                return;
            }
            if let Some(item) = lp.items.iter().find(|it| it.rect.contains(px, py)) {
                let tok = item.token.clone();
                let bid = lp.block_id;
                if self.session.set_code_lang(bid, &tok) {
                    self.dirty = true;
                    self.invalidate_layout();
                    actions.push(CanvasAction::DocumentEdited);
                }
                self.open_lang_picker = None;
                self.hovered_lang_picker_idx = None;
                return;
            }
            if lp.card.contains(px, py) {
                return;
            }
            let prev_bid = lp.block_id;
            self.open_lang_picker = None;
            self.hovered_lang_picker_idx = None;
            let hit_same_badge = self.layout_cache.as_ref().is_some_and(|l| {
                l.code_actions.iter().any(|c| {
                    c.rect.contains(px, py)
                        && matches!(c.action, CodeHitAction::OpenLangMenu(b, _, _, _) if b == prev_bid)
                })
            });
            if hit_same_badge {
                return;
            }
        }

        if let Some(slash) = self.compute_slash_overlay(self.last_canvas_w) {
            if let Some(track) = slash.scrollbar_track
                && track.contains(px, py)
            {
                let max_top = slash.total_count.saturating_sub(slash.vis_rows);
                let t = ((py - track.y) / track.h.max(1.0)).clamp(0.0, 1.0);
                self.slash_scroll_top = (t * max_top as f32).round() as usize;
                self.dragging_slash_scrollbar = true;
                return;
            }
            if let Some(item) = slash.items.iter().find(|it| it.rect.contains(px, py)) {
                let cmd = item.cmd;
                let needs_image = self.session.apply_slash_command(cmd);
                self.dirty = true;
                self.slash_selected_idx = 0;
                self.slash_scroll_top = 0;
                self.slash_wheel_accum = 0.0;
                self.desired_x = None;
                self.invalidate_layout();
                actions.push(CanvasAction::DocumentEdited);
                if needs_image {
                    actions.push(CanvasAction::RequestInsertImage);
                } else if matches!(cmd, SlashCommand::Equation | SlashCommand::InlineEquation) {
                    let pos = self.session.core().sel.head;
                    let eq_pos = Pos::new(pos.block, pos.offset.saturating_sub('\u{fffc}'.len_utf8()));
                    let fallback_pos = Pos::new(pos.block, 0);
                    let target_pos = if self.session.equation_at(eq_pos).is_some() {
                        eq_pos
                    } else if self.session.equation_at(pos).is_some() {
                        pos
                    } else {
                        fallback_pos
                    };
                    let source = self.session.equation_at(target_pos).unwrap_or_default();
                    actions.push(CanvasAction::EditEquation {
                        pos: target_pos,
                        source,
                    });
                }
                return;
            }
            if slash.card.contains(px, py) {
                return;
            }
            if let Some((bid, slash_at, _)) = self.session.slash_query() {
                self.slash_dismissed_at = Some((bid, slash_at));
            }
        }

        if let Some(wl) = self.compute_wikilink_overlay(self.last_canvas_w) {
            if let Some(item) = wl.items.iter().find(|it| it.rect.contains(px, py)) {
                let target = item.target.clone();
                if self.session.apply_wikilink(&target) {
                    self.dirty = true;
                    self.wikilink_selected_idx = 0;
                    self.wikilink_scroll_top = 0;
                    self.desired_x = None;
                    self.invalidate_layout();
                    actions.push(CanvasAction::DocumentEdited);
                }
                return;
            }
            if wl.card.contains(px, py) {
                return;
            }
            if let Some((bid, open_at, _)) = self.session.wikilink_query() {
                self.wikilink_dismissed_at = Some((bid, open_at));
            }
        }

        if let Some(bmenu) = self.compute_block_menu_overlay(self.last_canvas_w) {
            if let Some(btn) = bmenu.buttons.iter().find(|b| b.rect.contains(px, py)) {
                let mutated = match btn.action.clone() {
                    BlockMenuAction::Turn(bid, kind) => {
                        self.session.turn_block_into(bid, kind);
                        true
                    }
                    BlockMenuAction::FoldToggle(bid) => self.session.toggle_fold(bid),
                    BlockMenuAction::SetBg(bid, col) => {
                        self.session.set_block_bg(bid, col);
                        true
                    }
                    BlockMenuAction::SetAlign(bid, align) => {
                        self.session.set_block_align(bid, align);
                        true
                    }
                    BlockMenuAction::SetCodeLang(bid, lang) => {
                        self.session.set_code_lang(bid, lang)
                    }
                    BlockMenuAction::OpenLangPicker(bid) => {
                        let (ax, atop, abot) = self
                            .layout_cache
                            .as_ref()
                            .and_then(|l| {
                                l.code_actions.iter().find_map(|c| match c.action {
                                    CodeHitAction::OpenLangMenu(b, x, top, bot) if b == bid => {
                                        Some((x, top, bot))
                                    }
                                    _ => None,
                                })
                            })
                            .unwrap_or((px, py, py + 18.0));
                        let detected_lang = self.detect_lang_for_block(bid);
                        self.open_lang_picker = Some(CodeLangPickerState {
                            block_id: bid,
                            anchor_x: ax,
                            anchor_top: atop,
                            anchor_bottom: abot,
                            query: String::new(),
                            detected_lang,
                            selected_idx: 0,
                            scroll_top: 0,
                            wheel_accum: 0.0,
                            last_vis_rows: LANG_PICKER_MAX_VISIBLE,
                            dragging_scrollbar: false,
                        });
                        false
                    }
                    BlockMenuAction::SetCallout(bid, ty) => {
                        self.session.set_callout_type(bid, ty)
                    }
                    BlockMenuAction::CopySelection => {
                        let txt = self
                            .session
                            .copy_selection()
                            .or_else(|| {
                                self.session
                                    .core()
                                    .block(self.session.current_block_id())
                                    .map(|b| b.text.plain_text())
                            })
                            .unwrap_or_default();
                        actions.push(CanvasAction::CopyText { text: txt });
                        false
                    }
                    BlockMenuAction::CutSelection => {
                        if let Some(txt) = self.session.cut_selection() {
                            actions.push(CanvasAction::CopyText { text: txt });
                            true
                        } else {
                            false
                        }
                    }
                    BlockMenuAction::PasteText => {
                        actions.push(CanvasAction::RequestPaste);
                        false
                    }
                    BlockMenuAction::ClearMarks => {
                        self.session.clear_inline_marks();
                        true
                    }
                    BlockMenuAction::QuickInsertTodo => {
                        self.session.turn_current_into(RichBlockKind::Todo);
                        true
                    }
                    BlockMenuAction::QuickInsertColumns => {
                        if !self.session.add_column_in_active_grid(true) {
                            self.session.insert_columns(2);
                        }
                        true
                    }
                    BlockMenuAction::QuickInsertEquation => {
                        if let Some(pos) =
                            self.session.insert_display_equation(r"\sum_{i=1}^n x_i^2")
                        {
                            let source = self.session.equation_at(pos).unwrap_or_default();
                            actions.push(CanvasAction::EditEquation { pos, source });
                            true
                        } else {
                            false
                        }
                    }
                    BlockMenuAction::QuickInsertDatabase => {
                        self.session.insert_database("项目数据库", false);
                        true
                    }
                    BlockMenuAction::CopyBlockText(bid) => {
                        let txt = self
                            .session
                            .core()
                            .block(bid)
                            .map(|b| b.text.plain_text())
                            .unwrap_or_default();
                        actions.push(CanvasAction::CopyText { text: txt });
                        false
                    }
                    BlockMenuAction::MoveUp(bid) => self.session.move_block_up(bid),
                    BlockMenuAction::MoveDown(bid) => self.session.move_block_down(bid),
                    BlockMenuAction::Duplicate(bid) => {
                        self.session.duplicate_block(bid);
                        true
                    }
                    BlockMenuAction::InsertParagraphBelow(bid) => {
                        self.session.insert_paragraph_below(bid);
                        true
                    }
                    BlockMenuAction::AddColumn => self.session.add_column_in_active_grid(true),
                    BlockMenuAction::ExitContainer => self.session.exit_container_block(),
                    BlockMenuAction::Delete(bid) => {
                        self.session.delete_block(bid);
                        true
                    }
                };
                self.open_block_menu = None;
                self.open_block_menu_pos = None;
                self.hovered_block_menu_idx = None;
                self.invalidate_layout();
                if mutated {
                    self.dirty = true;
                    actions.push(CanvasAction::DocumentEdited);
                }
                return;
            }
            if bmenu.card.contains(px, py) {
                return;
            }
            self.open_block_menu = None;
            self.open_block_menu_pos = None;
        }

        if let Some(ibar) = self.compute_image_toolbar_overlay(self.last_canvas_w) {
            if let Some(btn) = ibar.buttons.iter().find(|b| b.rect.contains(px, py)) {
                let mutated = self.apply_image_toolbar_action(ibar.block_id, btn.action, ibar.avail_w);
                if mutated {
                    self.dirty = true;
                    self.invalidate_layout();
                    actions.push(CanvasAction::DocumentEdited);
                }
                return;
            }
            if ibar.card.contains(px, py) {
                return;
            }
        }

        if !self.read_only
            && let Some(layout) = &self.layout_cache
            && let Some(img) = layout.images.iter().rev().find(|im| {
                im.corner_handle.contains(px, py)
                    || im.right_handle.contains(px, py)
                    || im.left_handle.contains(px, py)
                    || im.box_rect.contains(px, py)
            })
        {
            self.open_block_menu = None;
            self.pending_caret_scroll = false;
            self.selected_image = Some(img.block_id);
            if img.corner_handle.contains(px, py) {
                self.resizing_image = Some(ImageResizeDrag {
                    block_id: img.block_id,
                    side: ImageHandleSide::Corner,
                    start_x: px,
                    start_w: img.box_rect.w,
                    avail_w: img.avail_w,
                    changed: false,
                });
            } else if img.right_handle.contains(px, py) {
                self.resizing_image = Some(ImageResizeDrag {
                    block_id: img.block_id,
                    side: ImageHandleSide::Right,
                    start_x: px,
                    start_w: img.box_rect.w,
                    avail_w: img.avail_w,
                    changed: false,
                });
            } else if img.left_handle.contains(px, py) {
                self.resizing_image = Some(ImageResizeDrag {
                    block_id: img.block_id,
                    side: ImageHandleSide::Left,
                    start_x: px,
                    start_w: img.box_rect.w,
                    avail_w: img.avail_w,
                    changed: false,
                });
            }
            return;
        }

        if !self.read_only
            && let Some(bubble) = self.compute_selection_bubble(self.last_canvas_w)
        {
            if let Some(btn) = bubble.buttons.iter().find(|b| b.rect.contains(px, py)) {
                match btn.action {
                    BubbleAction::Bold => self.session.toggle_bold(),
                    BubbleAction::Italic => self.session.toggle_italic(),
                    BubbleAction::Underline => self.session.toggle_underline(),
                    BubbleAction::Strike => self.session.toggle_strike(),
                    BubbleAction::Code => self.session.toggle_code(),
                    BubbleAction::Todo => self.session.turn_current_into(RichBlockKind::Todo),
                    BubbleAction::Clear => self.session.clear_inline_marks(),
                    BubbleAction::BgColor(c) => self.session.set_bg_color(c),
                    BubbleAction::TextColor(c) => self.session.set_text_color(c),
                }
                self.dirty = true;
                self.invalidate_layout();
                actions.push(CanvasAction::DocumentEdited);
                return;
            }
            if bubble.card.contains(px, py) {
                return;
            }
        }

        self.selected_image = None;

        // 内联数据库 / 实时目录 / 公式块命中（优先于光标落点）
        if let Some(db_hit) = self
            .layout_cache
            .as_ref()
            .and_then(|l| l.db_hits.iter().rev().find(|h| h.rect.contains(px, py)))
            .map(|h| (h.block_id, h.action.clone()))
        {
            self.open_block_menu = None;
            self.pending_caret_scroll = false;
            let (bid, act) = db_hit;
            match act {
                DbAction::SwitchView(v_idx) => {
                    self.db_active_view.insert(bid, v_idx);
                    self.db_view_rev = self.db_view_rev.wrapping_add(1);
                    self.invalidate_layout();
                }
                DbAction::AddRow if !self.read_only => {
                    if let Some(mut base) = self.session.inline_db(bid) {
                        let n = base.tables.first().map_or(1, |t| t.records.len() + 1);
                        database::db_add_row(&mut base, &format!("新记录 {n}"));
                        self.session.update_inline_db(bid, &base);
                        self.dirty = true;
                        self.invalidate_layout();
                        actions.push(CanvasAction::DocumentEdited);
                    }
                }
                DbAction::OpenInspector if !self.read_only => {
                    actions.push(CanvasAction::OpenDatabaseInspector { block_id: bid });
                }
                DbAction::ToggleSort(fid) => {
                    let v_idx = self.db_active_view.get(&bid).copied().unwrap_or(0);
                    if let Some(mut base) = self.session.inline_db(bid)
                        && database::db_toggle_sort(&mut base, v_idx, fid)
                    {
                        self.session.update_inline_db(bid, &base);
                        self.dirty = true;
                        self.invalidate_layout();
                        actions.push(CanvasAction::DocumentEdited);
                    }
                }
                DbAction::ToggleCheckbox(rid, fid) if !self.read_only => {
                    if let Some(mut base) = self.session.inline_db(bid)
                        && database::db_toggle_checkbox(&mut base, rid, fid)
                    {
                        self.session.update_inline_db(bid, &base);
                        self.dirty = true;
                        self.invalidate_layout();
                        actions.push(CanvasAction::DocumentEdited);
                    }
                }
                DbAction::CycleSelect(rid, fid) if !self.read_only => {
                    if let Some(mut base) = self.session.inline_db(bid)
                        && database::db_cycle_select(&mut base, rid, fid)
                    {
                        self.session.update_inline_db(bid, &base);
                        self.dirty = true;
                        self.invalidate_layout();
                        actions.push(CanvasAction::DocumentEdited);
                    }
                }
                DbAction::EditCell {
                    rec_id,
                    field_id,
                    field_name,
                    current_value,
                } if !self.read_only => {
                    actions.push(CanvasAction::EditDatabaseCell {
                        block_id: bid,
                        rec_id,
                        field_id,
                        field_name,
                        current_value,
                    });
                }
                _ => {}
            }
            return;
        }

        if let Some(code_act) = self
            .layout_cache
            .as_ref()
            .and_then(|l| l.code_actions.iter().rev().find(|c| c.rect.contains(px, py)))
            .map(|c| c.action.clone())
        {
            self.pending_caret_scroll = false;
            match code_act {
                CodeHitAction::OpenLangMenu(bid, ax, atop, abot) => {
                    if !self.read_only {
                        self.open_block_menu = None;
                        self.open_block_menu_pos = None;
                        let toggle_off = self
                            .open_lang_picker
                            .as_ref()
                            .is_some_and(|p| p.block_id == bid);
                        if toggle_off {
                            self.open_lang_picker = None;
                            self.hovered_lang_picker_idx = None;
                        } else {
                            let detected_lang = self.detect_lang_for_block(bid);
                            self.open_lang_picker = Some(CodeLangPickerState {
                                block_id: bid,
                                anchor_x: ax,
                                anchor_top: atop,
                                anchor_bottom: abot,
                                query: String::new(),
                                detected_lang,
                                selected_idx: 0,
                                scroll_top: 0,
                                wheel_accum: 0.0,
                                last_vis_rows: LANG_PICKER_MAX_VISIBLE,
                                dragging_scrollbar: false,
                            });
                            self.hovered_lang_picker_idx = None;
                        }
                    }
                }
                CodeHitAction::CopyCode(text) => {
                    self.open_block_menu = None;
                    actions.push(CanvasAction::CopyText { text });
                }
                CodeHitAction::EnterDiagramEdit(bid) => {
                    if !self.read_only {
                        self.open_block_menu = None;
                        self.diagram_force_source.insert(bid);
                        let end = self.session.core().len_of(bid);
                        self.session.set_caret(Pos::new(bid, end));
                        self.invalidate_layout();
                    }
                }
                CodeHitAction::ToggleDiagramSource(bid, currently_editing) => {
                    self.open_block_menu = None;
                    if currently_editing {
                        self.diagram_force_source.remove(&bid);
                        // 将光标移出当前图表块，回到纯预览态（思源风格）
                        if self.session.current_block_id() == bid {
                            let target = self
                                .session
                                .doc()
                                .blocks
                                .iter()
                                .position(|b| b.id == bid)
                                .and_then(|idx| self.session.doc().blocks.get(idx + 1).map(|b| b.id));
                            if let Some(next_id) = target {
                                self.session.set_caret(Pos::new(next_id, 0));
                            } else {
                                self.session.ensure_trailing_paragraph_and_focus();
                            }
                        }
                    } else if !self.read_only {
                        self.diagram_force_source.insert(bid);
                        let end = self.session.core().len_of(bid);
                        self.session.set_caret(Pos::new(bid, end));
                    }
                    self.invalidate_layout();
                }
            }
            return;
        }

        if let Some(toc_bid) = self
            .layout_cache
            .as_ref()
            .and_then(|l| l.tocs.iter().rev().find(|t| t.rect.contains(px, py)))
            .map(|t| t.block_id)
        {
            self.open_block_menu = None;
            actions.push(CanvasAction::JumpToBlock { block_id: toc_bid });
            return;
        }

        if !self.read_only
            && let Some(eq) = self
                .layout_cache
                .as_ref()
                .and_then(|l| l.equations.iter().rev().find(|e| e.rect.contains(px, py)))
                .map(|e| (e.pos, e.source.clone()))
        {
            self.open_block_menu = None;
            let len = self.session.core().len_of(eq.0.block);
            let after = (eq.0.offset + '\u{fffc}'.len_utf8()).min(len);
            self.session.set_caret(Pos::new(eq.0.block, after));
            self.pending_caret_scroll = false;
            actions.push(CanvasAction::EditEquation {
                pos: eq.0,
                source: eq.1,
            });
            return;
        }

        // 分栏空白区直点落位 & 文档末尾容器下方空白区自动新建/聚焦退出段落
        if !self.read_only
            && let Some(layout) = &self.layout_cache
        {
            let has_text_line_here = layout.lines.iter().any(|l| {
                py >= l.y
                    && py < l.y + l.h
                    && px >= l.col_x - 6.0
                    && px <= l.col_x + l.col_w + 6.0
            });
            let has_interactive_hit = layout.blocks.iter().any(|b| {
                b.gutter_rect.contains(px, py)
                    || b.fold_rect.is_some_and(|r| r.contains(px, py))
                    || b.checkbox_rect.is_some_and(|r| r.contains(px, py))
                    || b.timer_rect.is_some_and(|r| r.contains(px, py))
            }) || layout.wikilinks.iter().any(|w| w.rect.contains(px, py))
                || layout.links.iter().any(|l| l.rect.contains(px, py))
                || layout.cells.iter().any(|c| c.rect.contains(px, py));

            if !has_text_line_here && !has_interactive_hit {
                if let Some(col) = layout.hit_column_at(px, py) {
                    let has_line_at_or_below = layout.lines.iter().any(|l| {
                        l.col_x >= col.rect.x - 2.0
                            && l.col_x + l.col_w <= col.rect.x + col.rect.w + 2.0
                            && l.y >= col.rect.y - 2.0
                            && l.y <= col.rect.y + col.rect.h + 2.0
                            && l.y + l.h > py
                    });
                    if !has_line_at_or_below {
                        let col_id = col.col_id;
                        self.open_block_menu = None;
                        self.session.focus_column_end(col_id);
                        self.dirty = true;
                        self.invalidate_layout();
                        actions.push(CanvasAction::DocumentEdited);
                        return;
                    }
                }
                let last_bottom = layout
                    .blocks
                    .iter()
                    .map(|b| b.y + b.h)
                    .fold(0.0f32, f32::max);
                let last_is_container = self.session.doc().blocks.last().is_some_and(|b| {
                    matches!(
                        b.kind,
                        BlockKind::Grid
                            | BlockKind::Table(_)
                            | BlockKind::Code { .. }
                            | BlockKind::Quote
                            | BlockKind::Callout { .. }
                            | BlockKind::Raw { .. }
                            | BlockKind::Image { .. }
                    )
                });
                if last_is_container && py > last_bottom + 10.0 {
                    self.open_block_menu = None;
                    self.session.ensure_trailing_paragraph_and_focus();
                    self.dirty = true;
                    self.invalidate_layout();
                    actions.push(CanvasAction::DocumentEdited);
                    return;
                }
            }
        }

        enum HitAction {
            Gutter(BlockId),
            Fold(BlockId),
            Checkbox(BlockId),
            Timer {
                title: String,
                anchor_id: Option<String>,
            },
            WikiLink(String),
            Link(String),
            Caret(Pos),
            None,
        }

        let hit = if let Some(layout) = &self.layout_cache {
            if let Some(b) = layout
                .blocks
                .iter()
                .rev()
                .find(|b| b.fold_rect.is_some_and(|r| r.contains(px, py)))
            {
                HitAction::Fold(b.block_id)
            } else if let Some(d) = layout.decors.iter().rev().find_map(|d| match d {
                DrawDecor::FoldBadge { block_id, rect: r, .. } if r.contains(px, py) => {
                    Some(*block_id)
                }
                _ => None,
            }) {
                HitAction::Fold(d)
            } else if let Some(b) = layout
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
            } else if let Some(w) = layout.wikilinks.iter().rev().find(|w| w.rect.contains(px, py)) {
                HitAction::WikiLink(w.target.clone())
            } else if let Some(l) = layout.links.iter().rev().find(|l| {
                l.rect.contains(px, py)
                    && (l.url.starts_with("/storage/local/") || self.read_only || link_mod)
            }) {
                HitAction::Link(l.url.clone())
            } else if let Some(pos) = layout.hit_pos(px, py) {
                HitAction::Caret(pos)
            } else {
                HitAction::None
            }
        } else {
            HitAction::None
        };

        match hit {
            HitAction::Fold(block_id) => {
                self.open_block_menu = None;
                self.pending_caret_scroll = false;
                if self.session.toggle_fold(block_id) {
                    self.invalidate_layout();
                }
            }
            HitAction::WikiLink(title) => {
                self.open_block_menu = None;
                self.pending_caret_scroll = false;
                actions.push(CanvasAction::OpenWikiLink { title });
            }
            HitAction::Link(url) => {
                self.open_block_menu = None;
                self.pending_caret_scroll = false;
                actions.push(CanvasAction::OpenLink { url });
            }
            HitAction::Gutter(block_id) => {
                if self.read_only {
                    return;
                }
                self.pending_caret_scroll = false;
                let is_empty = self
                    .layout_cache
                    .as_ref()
                    .and_then(|l| l.blocks.iter().find(|b| b.block_id == block_id))
                    .is_some_and(|b| b.is_empty_para);
                if is_empty {
                    self.open_block_menu = None;
                    self.session.set_caret(Pos::new(block_id, 0));
                    self.session.insert_text("/");
                    self.dirty = true;
                    self.slash_selected_idx = 0;
                    self.slash_scroll_top = 0;
                    self.invalidate_layout();
                    actions.push(CanvasAction::DocumentEdited);
                } else if let Some((_, py)) = self.pointer_local {
                    self.dragging_block = Some(BlockDragState {
                        source_id: block_id,
                        start_y: py,
                        active: false,
                        target: None,
                    });
                } else if self.open_block_menu == Some(block_id) {
                    self.open_block_menu = None;
                    self.open_block_menu_pos = None;
                } else {
                    self.open_block_menu = Some(block_id);
                    self.open_block_menu_pos = None;
                    actions.push(CanvasAction::OpenBlockMenu { block_id });
                }
            }
            HitAction::Checkbox(block_id) => {
                if self.read_only {
                    return;
                }
                self.open_block_menu = None;
                self.pending_caret_scroll = false;
                self.session.toggle_todo(block_id);
                self.dirty = true;
                actions.push(CanvasAction::ToggleTodoChanged);
                actions.push(CanvasAction::DocumentEdited);
            }
            HitAction::Timer { title, anchor_id } => {
                self.open_block_menu = None;
                self.pending_caret_scroll = false;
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

        if self.open_lang_picker.is_some() {
            if ui.key_pressed_on(resp, Key::Escape) {
                ui.take_key(Key::Escape);
                self.open_lang_picker = None;
                self.hovered_lang_picker_idx = None;
                return;
            }
            let (bid, query_snapshot, detected_cached) = match self.open_lang_picker.as_ref() {
                Some(p) => (p.block_id, p.query.clone(), p.detected_lang.clone()),
                None => return,
            };
            let items =
                self.filtered_code_lang_items(bid, &query_snapshot, detected_cached.as_deref());
            if ui.key_pressed_on(resp, Key::Backspace) {
                if let Some(p) = self.open_lang_picker.as_mut() {
                    if command_held {
                        p.query.clear();
                    } else {
                        p.query.pop();
                    }
                    p.selected_idx = 0;
                    p.scroll_top = 0;
                    p.wheel_accum = 0.0;
                }
                return;
            }
            let ctrl_n = has_shortcut(&shortcuts, Shortcut::new('n').ctrl());
            let ctrl_p = has_shortcut(&shortcuts, Shortcut::new('p').ctrl());
            if !items.is_empty() {
                if ui.key_pressed_on(resp, Key::Up) || ctrl_p {
                    if let Some(p) = self.open_lang_picker.as_mut() {
                        p.selected_idx = if p.selected_idx == 0 {
                            items.len() - 1
                        } else {
                            p.selected_idx - 1
                        };
                        let vis = items.len().clamp(1, p.last_vis_rows.clamp(1, LANG_PICKER_MAX_VISIBLE));
                        if p.selected_idx < p.scroll_top {
                            p.scroll_top = p.selected_idx;
                        } else if p.selected_idx >= p.scroll_top + vis {
                            p.scroll_top = p.selected_idx + 1 - vis;
                        }
                    }
                    return;
                }
                if ui.key_pressed_on(resp, Key::Down) || ctrl_n {
                    if let Some(p) = self.open_lang_picker.as_mut() {
                        p.selected_idx = (p.selected_idx + 1) % items.len();
                        let vis = items.len().clamp(1, p.last_vis_rows.clamp(1, LANG_PICKER_MAX_VISIBLE));
                        if p.selected_idx < p.scroll_top {
                            p.scroll_top = p.selected_idx;
                        } else if p.selected_idx >= p.scroll_top + vis {
                            p.scroll_top = p.selected_idx + 1 - vis;
                        }
                    }
                    return;
                }
                if ui.key_pressed_on(resp, Key::PageDown) {
                    ui.take_key(Key::PageDown);
                    if let Some(p) = self.open_lang_picker.as_mut() {
                        let vis = p.last_vis_rows.clamp(1, LANG_PICKER_MAX_VISIBLE);
                        p.selected_idx = (p.selected_idx + vis).min(items.len() - 1);
                        let max_top = items.len().saturating_sub(vis);
                        p.scroll_top = p.selected_idx.saturating_sub(vis - 1).min(max_top);
                    }
                    return;
                }
                if ui.key_pressed_on(resp, Key::PageUp) {
                    ui.take_key(Key::PageUp);
                    if let Some(p) = self.open_lang_picker.as_mut() {
                        let vis = p.last_vis_rows.clamp(1, LANG_PICKER_MAX_VISIBLE);
                        p.selected_idx = p.selected_idx.saturating_sub(vis);
                        p.scroll_top = p.scroll_top.min(p.selected_idx);
                    }
                    return;
                }
                if ui.key_pressed_on(resp, Key::Home) {
                    if let Some(p) = self.open_lang_picker.as_mut() {
                        p.selected_idx = 0;
                        p.scroll_top = 0;
                    }
                    return;
                }
                if ui.key_pressed_on(resp, Key::End) {
                    if let Some(p) = self.open_lang_picker.as_mut() {
                        let vis = p.last_vis_rows.clamp(1, LANG_PICKER_MAX_VISIBLE);
                        p.selected_idx = items.len() - 1;
                        p.scroll_top = items.len().saturating_sub(vis);
                    }
                    return;
                }
                if ui.key_pressed_on(resp, Key::Enter) || ui.key_pressed_on(resp, Key::Tab) {
                    if ui.key_pressed_on(resp, Key::Enter) {
                        ui.take_key(Key::Enter);
                    }
                    if ui.key_pressed_on(resp, Key::Tab) {
                        ui.take_key(Key::Tab);
                    }
                    let idx = self
                        .open_lang_picker
                        .as_ref()
                        .map_or(0, |p| p.selected_idx.min(items.len() - 1));
                    let tok = items[idx].token.clone();
                    if self.session.set_code_lang(bid, &tok) {
                        self.dirty = true;
                        self.invalidate_layout();
                        actions.push(CanvasAction::DocumentEdited);
                    }
                    self.open_lang_picker = None;
                    self.hovered_lang_picker_idx = None;
                    return;
                }
            }
            return;
        }

        let alt_up = has_shortcut(&shortcuts, Shortcut::new(Key::Up).alt());
        let alt_down = has_shortcut(&shortcuts, Shortcut::new(Key::Down).alt());
        let alt_enter = has_shortcut(&shortcuts, Shortcut::new(Key::Enter).alt());

        // 阅读与编辑共用的导航/查找/专注/复制快捷键
        if has_shortcut(&shortcuts, Shortcut::command('f')) {
            actions.push(CanvasAction::OpenFindBar);
        }
        if has_shortcut(&shortcuts, Shortcut::command('[')) {
            actions.push(CanvasAction::NavBack);
        }
        if has_shortcut(&shortcuts, Shortcut::command(']')) {
            actions.push(CanvasAction::NavForward);
        }
        if has_shortcut(&shortcuts, Shortcut::command('.')) {
            actions.push(CanvasAction::ToggleFocusMode);
        }
        if self.read_only {
            if ui.key_pressed_on(resp, Key::SelectAll) {
                self.session.select_all();
            }
            if ui.key_pressed_on(resp, Key::Copy)
                && let Some(text) = self.session.copy_selection()
            {
                ui.copy_text(text);
            }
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
            if ui.key_pressed_on(resp, Key::Up) {
                let ext = shift_held || has_shift_for(&shortcuts, Key::Up);
                self.move_caret_vertical(-1, ext);
            }
            if ui.key_pressed_on(resp, Key::Down) {
                let ext = shift_held || has_shift_for(&shortcuts, Key::Down);
                self.move_caret_vertical(1, ext);
            }
            return;
        }

        let mut consumed_up = false;
        let mut consumed_down = false;
        let mut consumed_enter = false;
        let mut consumed_escape = false;
        let mut consumed_tab = false;
        let mut consumed_home_end = false;
        let ctrl_n = has_shortcut(&shortcuts, Shortcut::new('n').ctrl());
        let ctrl_p = has_shortcut(&shortcuts, Shortcut::new('p').ctrl());

        // 斜杠菜单键盘导航（仅在未按 Esc 暂时关闭时截获 Up/Down/PageUp/PageDown/Home/End/Ctrl+N/P/Enter/Tab/Escape）
        if let Some((bid, slash_at, query)) = self.session.slash_query()
            && self.slash_dismissed_at != Some((bid, slash_at))
        {
            let items = slash_items(&query);
            if ui.key_pressed_on(resp, Key::Escape) {
                ui.take_key(Key::Escape);
                self.slash_dismissed_at = Some((bid, slash_at));
                consumed_escape = true;
            } else if !items.is_empty() {
                let slash_up = (!alt_up && ui.key_pressed_on(resp, Key::Up)) || ctrl_p;
                let slash_down = (!alt_down && ui.key_pressed_on(resp, Key::Down)) || ctrl_n;
                if slash_up {
                    self.slash_selected_idx = if self.slash_selected_idx == 0 {
                        items.len() - 1
                    } else {
                        self.slash_selected_idx - 1
                    };
                    self.sync_slash_scroll(items.len());
                    consumed_up = true;
                } else if slash_down {
                    self.slash_selected_idx = (self.slash_selected_idx + 1) % items.len();
                    self.sync_slash_scroll(items.len());
                    consumed_down = true;
                } else if ui.key_pressed_on(resp, Key::Home) && !command_held {
                    self.slash_selected_idx = 0;
                    self.sync_slash_scroll(items.len());
                    consumed_home_end = true;
                } else if ui.key_pressed_on(resp, Key::End) && !command_held {
                    self.slash_selected_idx = items.len() - 1;
                    self.sync_slash_scroll(items.len());
                    consumed_home_end = true;
                } else if ui.key_pressed_on(resp, Key::PageDown) {
                    ui.take_key(Key::PageDown);
                    let step = self.last_slash_vis_rows.max(1);
                    self.slash_selected_idx = (self.slash_selected_idx + step).min(items.len() - 1);
                    self.sync_slash_scroll(items.len());
                    consumed_down = true;
                } else if ui.key_pressed_on(resp, Key::PageUp) {
                    ui.take_key(Key::PageUp);
                    let step = self.last_slash_vis_rows.max(1);
                    self.slash_selected_idx = self.slash_selected_idx.saturating_sub(step);
                    self.sync_slash_scroll(items.len());
                    consumed_up = true;
                } else if ui.key_pressed_on(resp, Key::Enter) || ui.key_pressed_on(resp, Key::Tab) {
                    if ui.key_pressed_on(resp, Key::Enter) {
                        ui.take_key(Key::Enter);
                    }
                    if ui.key_pressed_on(resp, Key::Tab) {
                        ui.take_key(Key::Tab);
                        consumed_tab = true;
                    }
                    let idx = self.slash_selected_idx.min(items.len() - 1);
                    let cmd = items[idx].cmd;
                    let needs_image = self.session.apply_slash_command(cmd);
                    self.dirty = true;
                    self.slash_selected_idx = 0;
                    self.slash_scroll_top = 0;
                    self.slash_wheel_accum = 0.0;
                    self.desired_x = None;
                    actions.push(CanvasAction::DocumentEdited);
                    if needs_image {
                        actions.push(CanvasAction::RequestInsertImage);
                    } else if matches!(cmd, SlashCommand::Equation | SlashCommand::InlineEquation) {
                        let pos = self.session.core().sel.head;
                        let eq_pos = Pos::new(pos.block, pos.offset.saturating_sub('\u{fffc}'.len_utf8()));
                        let fallback_pos = Pos::new(pos.block, 0);
                        let target_pos = if self.session.equation_at(eq_pos).is_some() {
                            eq_pos
                        } else if self.session.equation_at(pos).is_some() {
                            pos
                        } else {
                            fallback_pos
                        };
                        let source = self.session.equation_at(target_pos).unwrap_or_default();
                        actions.push(CanvasAction::EditEquation {
                            pos: target_pos,
                            source,
                        });
                    }
                    consumed_enter = true;
                }
            }
        }

        if !consumed_escape
            && !consumed_enter
            && let Some((bid, open_at, query)) = self.session.wikilink_query()
            && self.wikilink_dismissed_at != Some((bid, open_at))
        {
            let items = self.filtered_wikilink_items(&query);
            if ui.key_pressed_on(resp, Key::Escape) {
                ui.take_key(Key::Escape);
                self.wikilink_dismissed_at = Some((bid, open_at));
                consumed_escape = true;
            } else if !items.is_empty() {
                let wl_up = (!alt_up && ui.key_pressed_on(resp, Key::Up)) || ctrl_p;
                let wl_down = (!alt_down && ui.key_pressed_on(resp, Key::Down)) || ctrl_n;
                if wl_up {
                    self.wikilink_selected_idx = if self.wikilink_selected_idx == 0 {
                        items.len() - 1
                    } else {
                        self.wikilink_selected_idx - 1
                    };
                    self.sync_wikilink_scroll(items.len());
                    consumed_up = true;
                } else if wl_down {
                    self.wikilink_selected_idx = (self.wikilink_selected_idx + 1) % items.len();
                    self.sync_wikilink_scroll(items.len());
                    consumed_down = true;
                } else if ui.key_pressed_on(resp, Key::Home) && !command_held {
                    self.wikilink_selected_idx = 0;
                    self.sync_wikilink_scroll(items.len());
                    consumed_home_end = true;
                } else if ui.key_pressed_on(resp, Key::End) && !command_held {
                    self.wikilink_selected_idx = items.len() - 1;
                    self.sync_wikilink_scroll(items.len());
                    consumed_home_end = true;
                } else if ui.key_pressed_on(resp, Key::PageDown) {
                    ui.take_key(Key::PageDown);
                    let step = self.last_wikilink_vis_rows.max(1);
                    self.wikilink_selected_idx =
                        (self.wikilink_selected_idx + step).min(items.len() - 1);
                    self.sync_wikilink_scroll(items.len());
                    consumed_down = true;
                } else if ui.key_pressed_on(resp, Key::PageUp) {
                    ui.take_key(Key::PageUp);
                    let step = self.last_wikilink_vis_rows.max(1);
                    self.wikilink_selected_idx = self.wikilink_selected_idx.saturating_sub(step);
                    self.sync_wikilink_scroll(items.len());
                    consumed_up = true;
                } else if ui.key_pressed_on(resp, Key::Enter) || ui.key_pressed_on(resp, Key::Tab) {
                    if ui.key_pressed_on(resp, Key::Enter) {
                        ui.take_key(Key::Enter);
                    }
                    if ui.key_pressed_on(resp, Key::Tab) {
                        ui.take_key(Key::Tab);
                        consumed_tab = true;
                    }
                    let idx = self.wikilink_selected_idx.min(items.len() - 1);
                    let target = items[idx].0.clone();
                    if self.session.apply_wikilink(&target) {
                        self.dirty = true;
                        self.wikilink_selected_idx = 0;
                        self.wikilink_scroll_top = 0;
                        self.desired_x = None;
                        self.invalidate_layout();
                        actions.push(CanvasAction::DocumentEdited);
                    }
                    consumed_enter = true;
                }
            }
        }

        // 若块菜单或图片选中态打开，优先用 Escape 收起它
        if !consumed_escape && self.open_block_menu.is_some() && ui.key_pressed_on(resp, Key::Escape)
        {
            ui.take_key(Key::Escape);
            self.open_block_menu = None;
            self.open_block_menu_pos = None;
            consumed_escape = true;
        }
        if !consumed_escape && self.selected_image.is_some() && ui.key_pressed_on(resp, Key::Escape)
        {
            ui.take_key(Key::Escape);
            self.selected_image = None;
            self.resizing_image = None;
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
        if has_shortcut(&shortcuts, Shortcut::command('s').shift())
            || has_shortcut(&shortcuts, Shortcut::command('x').shift())
        {
            self.session.toggle_strike();
            self.dirty = true;
            actions.push(CanvasAction::DocumentEdited);
        }
        if has_shortcut(&shortcuts, Shortcut::command('l').shift()) {
            let cur = self.session.current_block_id();
            self.session.set_block_align(cur, Align::Left);
            self.dirty = true;
            self.invalidate_layout();
            actions.push(CanvasAction::DocumentEdited);
        }
        if has_shortcut(&shortcuts, Shortcut::command('e').shift()) {
            let cur = self.session.current_block_id();
            self.session.set_block_align(cur, Align::Center);
            self.dirty = true;
            self.invalidate_layout();
            actions.push(CanvasAction::DocumentEdited);
        }
        if has_shortcut(&shortcuts, Shortcut::command('r').shift()) {
            let cur = self.session.current_block_id();
            self.session.set_block_align(cur, Align::Right);
            self.dirty = true;
            self.invalidate_layout();
            actions.push(CanvasAction::DocumentEdited);
        }
        if has_shortcut(&shortcuts, Shortcut::command('h').shift()) {
            actions.push(CanvasAction::OpenFindReplaceBar);
        }
        if has_shortcut(&shortcuts, Shortcut::command('e')) {
            self.session.toggle_code();
            self.dirty = true;
            actions.push(CanvasAction::DocumentEdited);
        }
        if has_shortcut(&shortcuts, Shortcut::command('1')) {
            self.session.turn_current_into(RichBlockKind::Heading(1));
            self.dirty = true;
            actions.push(CanvasAction::DocumentEdited);
        }
        if has_shortcut(&shortcuts, Shortcut::command('2')) {
            self.session.turn_current_into(RichBlockKind::Heading(2));
            self.dirty = true;
            actions.push(CanvasAction::DocumentEdited);
        }
        if has_shortcut(&shortcuts, Shortcut::command('3')) {
            self.session.turn_current_into(RichBlockKind::Heading(3));
            self.dirty = true;
            actions.push(CanvasAction::DocumentEdited);
        }
        if has_shortcut(&shortcuts, Shortcut::command('0')) {
            self.session.turn_current_into(RichBlockKind::Paragraph);
            self.dirty = true;
            actions.push(CanvasAction::DocumentEdited);
        }
        if has_shortcut(&shortcuts, Shortcut::command('4').shift()) {
            self.session.turn_current_into(RichBlockKind::Todo);
            self.dirty = true;
            self.invalidate_layout();
            actions.push(CanvasAction::DocumentEdited);
        }
        if has_shortcut(&shortcuts, Shortcut::command('5').shift()) {
            self.session.turn_current_into(RichBlockKind::Bullet);
            self.dirty = true;
            self.invalidate_layout();
            actions.push(CanvasAction::DocumentEdited);
        }
        if has_shortcut(&shortcuts, Shortcut::command('6').shift()) {
            self.session.turn_current_into(RichBlockKind::Ordered);
            self.dirty = true;
            self.invalidate_layout();
            actions.push(CanvasAction::DocumentEdited);
        }
        if has_shortcut(&shortcuts, Shortcut::command('7').shift()) {
            self.session.insert_toggle();
            self.dirty = true;
            self.invalidate_layout();
            actions.push(CanvasAction::DocumentEdited);
        }
        if has_shortcut(&shortcuts, Shortcut::command('8').shift()) {
            self.session.turn_current_into(RichBlockKind::Code(String::new()));
            self.dirty = true;
            self.invalidate_layout();
            actions.push(CanvasAction::DocumentEdited);
        }
        if has_shortcut(&shortcuts, Shortcut::command('9').shift()) {
            self.session.turn_current_into(RichBlockKind::Quote);
            self.dirty = true;
            self.invalidate_layout();
            actions.push(CanvasAction::DocumentEdited);
        }
        if has_shortcut(&shortcuts, Shortcut::command('m').shift()) {
            if let Some(pos) = self.session.insert_display_equation(r"\sum_{i=1}^n x_i^2") {
                let source = self.session.equation_at(pos).unwrap_or_default();
                self.dirty = true;
                self.invalidate_layout();
                actions.push(CanvasAction::DocumentEdited);
                actions.push(CanvasAction::EditEquation { pos, source });
            }
        }
        if has_shortcut(&shortcuts, Shortcut::command('d')) {
            let cur = self.session.current_block_id();
            self.session.duplicate_block(cur);
            self.dirty = true;
            actions.push(CanvasAction::DocumentEdited);
        }
        if alt_up || has_shortcut(&shortcuts, Shortcut::command(Key::Up).shift()) {
            let cur = self.session.current_block_id();
            if self.session.move_block_up(cur) {
                self.dirty = true;
                self.desired_x = None;
                actions.push(CanvasAction::DocumentEdited);
            }
            consumed_up = true;
        }
        if alt_down || has_shortcut(&shortcuts, Shortcut::command(Key::Down).shift()) {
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

        // 跳出容器块：Alt+Enter 始终跳出；macOS 上 Ctrl+Enter 亦始终跳出（即使当前是待办）
        if !consumed_enter
            && (alt_enter || (has_shortcut(&shortcuts, Shortcut::new(Key::Enter).ctrl()) && !command_held))
        {
            if self.session.exit_container_block() {
                self.dirty = true;
                self.desired_x = None;
                self.invalidate_layout();
                actions.push(CanvasAction::DocumentEdited);
            }
            consumed_enter = true;
        }

        // 多栏内部左右切栏：Ctrl+Tab / Ctrl+Shift+Tab
        if !consumed_tab && self.session.active_grid_info().is_some() {
            if has_shortcut(&shortcuts, Shortcut::new(Key::Tab).ctrl().shift()) {
                ui.take_key(Key::Tab);
                self.session.focus_adjacent_column(-1);
                self.desired_x = None;
                consumed_tab = true;
            } else if has_shortcut(&shortcuts, Shortcut::new(Key::Tab).ctrl()) {
                ui.take_key(Key::Tab);
                self.session.focus_adjacent_column(1);
                self.desired_x = None;
                consumed_tab = true;
            }
        }

        // 结构与文本编辑键
        if !consumed_enter && ui.key_pressed_on(resp, Key::Enter) {
            if command_held && (shift_held || has_shift_for(&shortcuts, Key::Enter)) {
                let cur = self.session.current_block_id();
                if self.session.toggle_fold(cur) {
                    self.dirty = true;
                    self.invalidate_layout();
                    actions.push(CanvasAction::DocumentEdited);
                }
            } else if command_held
                && self.session.active_block_kind() == Some(RichBlockKind::Todo)
            {
                let cur = self.session.current_block_id();
                self.session.toggle_todo(cur);
                self.dirty = true;
                self.invalidate_layout();
                actions.push(CanvasAction::ToggleTodoChanged);
                actions.push(CanvasAction::DocumentEdited);
            } else if command_held {
                if self.session.exit_container_block() {
                    self.dirty = true;
                    self.desired_x = None;
                    self.invalidate_layout();
                    actions.push(CanvasAction::DocumentEdited);
                }
            } else if (shift_held || has_shift_for(&shortcuts, Key::Enter)) && !command_held {
                self.session.soft_line_break();
                self.dirty = true;
                self.desired_x = None;
                self.invalidate_layout();
                actions.push(CanvasAction::DocumentEdited);
            } else {
                let prev_bid = self.session.current_block_id();
                let was_empty_display_eq = self.session.core().block(prev_bid).is_some_and(|b| {
                    b.kind == BlockKind::Text
                        && b.align == Align::Center
                        && b.text.text == "\u{fffc}"
                        && b.text.runs.len() == 1
                        && b.text.runs[0]
                            .marks
                            .inline
                            .as_ref()
                            .and_then(Inline::equation)
                            == Some("")
                });
                self.session.enter();
                self.dirty = true;
                self.desired_x = None;
                actions.push(CanvasAction::DocumentEdited);
                if !was_empty_display_eq
                    && self.session.core().block(prev_bid).is_some_and(|b| {
                        b.kind == BlockKind::Text
                            && b.align == Align::Center
                            && b.text.text == "\u{fffc}"
                            && b.text.runs.len() == 1
                            && b.text.runs[0]
                                .marks
                                .inline
                                .as_ref()
                                .and_then(Inline::equation)
                                == Some("")
                    })
                {
                    actions.push(CanvasAction::EditEquation {
                        pos: Pos::new(prev_bid, 0),
                        source: String::new(),
                    });
                }
            }
        }
        if ui.key_pressed_on(resp, Key::Backspace) {
            if let Some(img_id) = self.selected_image.take() {
                self.resizing_image = None;
                self.session.delete_block(img_id);
                self.dirty = true;
                self.desired_x = None;
                self.invalidate_layout();
                actions.push(CanvasAction::DocumentEdited);
                return;
            }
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
            if let Some(img_id) = self.selected_image.take() {
                self.resizing_image = None;
                self.session.delete_block(img_id);
                self.dirty = true;
                self.desired_x = None;
                self.invalidate_layout();
                actions.push(CanvasAction::DocumentEdited);
                return;
            }
            self.session.delete_forward();
            self.dirty = true;
            self.desired_x = None;
            actions.push(CanvasAction::DocumentEdited);
        }
        if !consumed_tab && ui.key_pressed_on(resp, Key::Tab) {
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

        if !consumed_home_end
            && (has_shortcut(&shortcuts, Shortcut::command(Key::Home))
                || has_shortcut(&shortcuts, Shortcut::command(Key::Home).shift())
                || has_shortcut(&shortcuts, Shortcut::command(Key::Up)))
        {
            let ext = shift_held || has_shift_for(&shortcuts, Key::Home);
            self.jump_doc_edge(false, ext);
            consumed_home_end = true;
            consumed_up = true;
        }
        if !consumed_home_end
            && (has_shortcut(&shortcuts, Shortcut::command(Key::End))
                || has_shortcut(&shortcuts, Shortcut::command(Key::End).shift())
                || has_shortcut(&shortcuts, Shortcut::command(Key::Down)))
        {
            let ext = shift_held || has_shift_for(&shortcuts, Key::End);
            self.jump_doc_edge(true, ext);
            consumed_home_end = true;
            consumed_down = true;
        }
        if !consumed_home_end && ui.key_pressed_on(resp, Key::Home) {
            let ext = shift_held
                || has_shift_for(&shortcuts, Key::Home)
                || has_shift_for(&shortcuts, Key::Left);
            self.desired_x = None;
            self.session.move_home(ext);
        }
        if !consumed_home_end && ui.key_pressed_on(resp, Key::End) {
            let ext = shift_held
                || has_shift_for(&shortcuts, Key::End)
                || has_shift_for(&shortcuts, Key::Right);
            self.desired_x = None;
            self.session.move_end(ext);
        }

        if !consumed_up && ui.key_pressed_on(resp, Key::PageUp) {
            ui.take_key(Key::PageUp);
            self.move_caret_vertical_by(-12, shift_held);
            consumed_up = true;
        }
        if !consumed_down && ui.key_pressed_on(resp, Key::PageDown) {
            ui.take_key(Key::PageDown);
            self.move_caret_vertical_by(12, shift_held);
            consumed_down = true;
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

    fn jump_doc_edge(&mut self, to_end: bool, extend: bool) {
        self.desired_x = None;
        let units: Vec<_> = self
            .session
            .core()
            .units()
            .into_iter()
            .filter(|u| u.id != TITLE)
            .collect();
        let target = if to_end {
            units.last().copied()
        } else {
            units.first().copied()
        };
        if let Some(u) = target {
            let off = if to_end && u.text {
                self.session.core().len_of(u.id)
            } else {
                0
            };
            let pos = Pos::new(u.id, off);
            if extend {
                self.session.extend_selection_to(pos);
            } else {
                self.session.set_caret(pos);
            }
        }
    }

    fn move_caret_vertical(&mut self, dir: i32, extend: bool) {
        self.move_caret_vertical_by(dir, extend);
    }

    fn move_caret_vertical_by(&mut self, delta_lines: i32, extend: bool) {
        let head = self.session.core().sel.head;
        let next_pos = if let Some(layout) = &self.layout_cache
            && let Some(line_idx) = layout.line_index_for_pos(head)
            && !layout.lines.is_empty()
        {
            let cur_line = &layout.lines[line_idx];
            let target_x = self
                .desired_x
                .unwrap_or_else(|| cur_line.x_for_offset(head.offset));
            self.desired_x = Some(target_x);
            let max_i = (layout.lines.len() - 1) as isize;
            let raw = line_idx as isize + delta_lines as isize;
            let clamped = raw.clamp(0, max_i) as usize;
            if clamped == line_idx && delta_lines.abs() == 1 {
                None
            } else {
                let target_line = &layout.lines[clamped];
                Some(Pos::new(
                    target_line.block_id,
                    target_line.offset_for_x(target_x),
                ))
            }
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
        let next_unit = if delta_lines < 0 {
            idx.checked_sub(1).map(|i| units[i])
        } else {
            units.get(idx + 1).copied()
        };
        if let Some(u) = next_unit {
            let pos = if delta_lines < 0 && u.text {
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
        self.last_canvas_w = rect.w;
        let dpr = if frame.scale().is_finite() {
            frame.scale().clamp(1.0, 3.0)
        } else {
            1.0
        };
        let dpr_tenths = (dpr * 10.0).round() as u16;
        self.last_dpr_tenths = dpr_tenths;

        let key = LayoutKey {
            revision: self.session.revision(),
            db_view_rev: self.db_view_rev,
            diagram_rev: self.diagram_rev,
            dpr_tenths,
            width_px: rect.w.round() as i32,
            dark,
            eq_preview_hash: self.eq_preview_hash(),
            inline_img_caret_hash: self.inline_img_caret_hash(),
            allow_remote_images: self.allow_remote_images,
            active_diagram_block: self.active_diagram_block(),
            force_src_hash: self.force_src_hash(),
            preedit: self.preedit.clone(),
            preedit_cursor: self.preedit_cursor,
        };

        if self.layout_dirty || self.layout_key.as_ref() != Some(&key) || self.layout_cache.is_none()
        {
            let layout = {
                let Self {
                    session,
                    image_cache,
                    active_note_images,
                    allow_remote_images,
                    db_active_view,
                    db_parse_cache,
                    highlight_cache,
                    math_cache,
                    diagram_cache,
                    diagram_cache_bytes,
                    diagram_last_ready,
                    diagram_debounce,
                    active_diagram_keys,
                    diagram_force_source,
                    sync_diagram_render,
                    pending_diagram_requests,
                    pending_image_requests,
                    editing_eq_preview,
                    read_only,
                    focused,
                    ..
                } = self;
                active_diagram_keys.clear();
                active_note_images.clear();
                let editing_caret = (!*read_only && *focused).then_some(session.core().sel.head);
                build_layout(
                    frame,
                    rect.w,
                    dark,
                    dpr,
                    *read_only,
                    *sync_diagram_render,
                    *allow_remote_images,
                    session,
                    image_cache,
                    active_note_images,
                    db_active_view,
                    db_parse_cache,
                    highlight_cache,
                    math_cache,
                    diagram_cache,
                    diagram_cache_bytes,
                    diagram_last_ready,
                    diagram_debounce,
                    active_diagram_keys,
                    diagram_force_source,
                    pending_diagram_requests,
                    pending_image_requests,
                    editing_eq_preview.as_ref(),
                    editing_caret,
                )
            };
            self.total_height = layout.total_height;
            if (self.total_height - rect.h).abs() > 2.0
                && (self.total_height - self.last_synced_height).abs() > 2.0
            {
                self.last_synced_height = self.total_height;
                self.height_sync_needed = true;
            }
            self.layout_cache = Some(layout);
            self.layout_key = Some(key);
            self.layout_dirty = false;
        }

        // 预先刷新查找结果缓存，避免在绘制闭包内重复全量扫描文档
        if !self.find_query.is_empty() {
            let q = self.find_query.clone();
            let _ = self.cached_find_matches(&q);
        }

        let ox = rect.x;
        let oy = rect.y;
        let canvas_bg = theme.surface;
        let sel_color = theme.accent.alpha(if dark { 0.34 } else { 0.22 });
        let head = self.session.core().sel.head;
        let has_range_sel = !self.session.core().sel.is_collapsed();
        let active_cell = self.session.core().cell_of(head.block);
        let units = if has_range_sel {
            self.session.core().units()
        } else {
            Vec::new()
        };
        let has_vp = self.visible_viewport.1 > self.visible_viewport.0;
        let cull_top = if has_vp {
            (self.visible_viewport.0 - 240.0).max(0.0)
        } else {
            0.0
        };
        let cull_bot = if has_vp {
            self.visible_viewport.1 + 240.0
        } else {
            f32::INFINITY
        };

        let mut computed_caret: Option<Rect> = None;
        let mut first_sel_rect: Option<Rect> = None;

        frame.within(rect, |frame| {
            // 1. 底层画布背景
            frame.rect(rect, canvas_bg);

            let Some(layout) = &self.layout_cache else {
                return;
            };

            // 2. 装饰容器层（引用/提示框/代码块/表格底色/分割线/标题底线，视口裁剪）
            for decor in &layout.decors {
                let (dy0, dy1) = decor.y_span();
                if dy1 < cull_top || dy0 > cull_bot {
                    continue;
                }
                match decor {
                    DrawDecor::BlockBgTint {
                        rect: br,
                        color_name,
                    } => {
                        if let Some(bg_col) = map_block_bg(color_name, dark) {
                            let r = Rect::new(ox + br.x, oy + br.y, br.w, br.h);
                            frame.rounded(r, 6.0, bg_col);
                        }
                    }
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
                    DrawDecor::ColumnDivider { x, y, h } => {
                        frame.rect(
                            Rect::new(ox + x, oy + y, 1.0, *h),
                            theme.border.alpha(if dark { 0.65 } else { 0.8 }),
                        );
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
                    DrawDecor::DisplayEquationCard {
                        rect: er,
                        rendered,
                        raw,
                        cache_key,
                        bitmap_size,
                        err_msg,
                    } => {
                        let r = Rect::new(ox + er.x, oy + er.y, er.w, er.h);
                        let bg = if dark {
                            Color::hex(0x191D2C)
                        } else {
                            Color::hex(0xF5F6FC)
                        };
                        let stroke = if err_msg.is_some() {
                            Color::hex(0xEF4444).alpha(0.55)
                        } else {
                            Color::hex(0x6366F1).alpha(if dark { 0.40 } else { 0.25 })
                        };
                        frame.rounded(r, 8.0, bg);
                        frame.stroke_rounded(r, 8.0, StrokeStyle::new(1.0), stroke, rect);
                        frame.text_line(
                            Font::mono(10.5).weight(FontWeight::SEMIBOLD),
                            (r.x + 10.0, r.y + 16.0),
                            "∑ 公式",
                            TextDirection::Ltr,
                            Color::hex(0x6366F1),
                            rect,
                        );
                        if let Some(ck) = cache_key
                            && let Some((bw, bh)) = bitmap_size
                            && let Some(Ok(math_bmp)) = self.math_cache.get(ck)
                        {
                            let bmp = &math_bmp.bitmap;
                            let bx = r.x + ((r.w - bw) * 0.5).max(12.0);
                            let by = r.y + 22.0 + ((r.h - 42.0 - bh) * 0.5).max(0.0);
                            frame.pixels_scaled(
                                Rect::new(bx, by, *bw, *bh),
                                bmp.width,
                                bmp.height,
                                &bmp.rgba,
                                rect,
                            );
                        } else {
                            let eq_font = Font::ui(18.5).weight(FontWeight::MEDIUM);
                            let eq_w = frame.measure_line(eq_font, rendered, TextDirection::Ltr);
                            frame.text_line(
                                eq_font,
                                (r.x + ((r.w - eq_w) * 0.5).max(16.0), r.y + 44.0),
                                rendered,
                                TextDirection::Ltr,
                                theme.foreground,
                                rect,
                            );
                        }
                        let hint_font = Font::mono(10.5);
                        if let Some(err) = err_msg {
                            let short_err = if err.chars().count() > 56 {
                                format!("{}…", err.chars().take(54).collect::<String>())
                            } else {
                                err.clone()
                            };
                            let ew = frame.measure_line(hint_font, &short_err, TextDirection::Ltr);
                            frame.text_line(
                                hint_font,
                                (r.x + ((r.w - ew) * 0.5).max(12.0), r.y + r.h - 9.0),
                                &short_err,
                                TextDirection::Ltr,
                                Color::hex(0xEF4444),
                                rect,
                            );
                        } else {
                            let hint = if raw.chars().count() > 64 {
                                format!("{}…  (点击编辑)", raw.chars().take(60).collect::<String>())
                            } else {
                                format!("{raw}  (点击编辑)")
                            };
                            let hw = frame.measure_line(hint_font, &hint, TextDirection::Ltr);
                            frame.text_line(
                                hint_font,
                                (r.x + ((r.w - hw) * 0.5).max(12.0), r.y + r.h - 9.0),
                                &hint,
                                TextDirection::Ltr,
                                theme.muted_foreground.alpha(0.75),
                                rect,
                            );
                        }
                    }
                    DrawDecor::DiagramCard {
                        rect: dr,
                        label,
                        cache_key,
                        last_ready_block,
                        is_pending,
                        err_msg,
                        prefer_light_paper,
                        lang_rect,
                        lang_badge,
                        copy_rect,
                        toggle_rect,
                        toggle_label,
                    } => {
                        let r = Rect::new(ox + dr.x, oy + dr.y, dr.w, dr.h);
                        let card_bg = if dark {
                            Color::hex(0x141923)
                        } else {
                            Color::hex(0xFAFBFD)
                        };
                        frame.rounded(r, 8.0, card_bg);
                        frame.stroke_rounded(
                            r,
                            8.0,
                            StrokeStyle::new(1.0),
                            if err_msg.is_some() {
                                Color::hex(0xEF4444).alpha(0.50)
                            } else {
                                theme.border
                            },
                            rect,
                        );
                        // 顶部轻栏
                        let hdr_h = 28.0;
                        frame.rect(
                            Rect::new(r.x + 1.0, r.y + hdr_h, r.w - 2.0, 1.0),
                            theme.border.alpha(0.65),
                        );
                        let hfont = Font::ui(11.5).weight(FontWeight::SEMIBOLD);
                        frame.text_line(
                            hfont,
                            (r.x + 10.0, r.y + 18.0),
                            label,
                            TextDirection::Ltr,
                            theme.muted_foreground,
                            rect,
                        );
                        let btn_font = Font::ui(11.0);
                        if let (Some(lr), Some(lb)) = (lang_rect, lang_badge) {
                            let br = Rect::new(ox + lr.x, oy + lr.y, lr.w, lr.h);
                            frame.rounded(br, 4.0, theme.surface.alpha(if dark { 0.7 } else { 0.9 }));
                            frame.stroke_rounded(br, 4.0, StrokeStyle::new(1.0), theme.border, rect);
                            let lf = Font::ui(10.5).weight(FontWeight::MEDIUM);
                            let bm = frame.metrics(lf);
                            let base = br.y + (br.h - bm.ascent - bm.descent) * 0.5 + bm.ascent;
                            let lw = frame.measure_line(lf, lb, TextDirection::Ltr);
                            frame.text_line(lf, (br.x + (br.w - lw) * 0.5, base), lb, TextDirection::Ltr, theme.muted_foreground, rect);
                        }
                        if let (Some(tr), Some(tl)) = (toggle_rect, toggle_label) {
                            let br = Rect::new(ox + tr.x, oy + tr.y, tr.w, tr.h);
                            frame.rounded(br, 4.0, theme.accent.alpha(if dark { 0.20 } else { 0.10 }));
                            let bm = frame.metrics(btn_font);
                            let base = br.y + (br.h - bm.ascent - bm.descent) * 0.5 + bm.ascent;
                            let lw = frame.measure_line(btn_font, tl, TextDirection::Ltr);
                            frame.text_line(btn_font, (br.x + (br.w - lw) * 0.5, base), tl, TextDirection::Ltr, theme.accent, rect);
                        }
                        if let Some(cr) = copy_rect {
                            let br = Rect::new(ox + cr.x, oy + cr.y, cr.w, cr.h);
                            frame.rounded(br, 4.0, theme.surface.alpha(if dark { 0.7 } else { 0.9 }));
                            frame.stroke_rounded(br, 4.0, StrokeStyle::new(1.0), theme.border, rect);
                            let bm = frame.metrics(btn_font);
                            let base = br.y + (br.h - bm.ascent - bm.descent) * 0.5 + bm.ascent;
                            let lw = frame.measure_line(btn_font, "复制", TextDirection::Ltr);
                            frame.text_line(btn_font, (br.x + (br.w - lw) * 0.5, base), "复制", TextDirection::Ltr, theme.muted_foreground, rect);
                        }
                        // 主体绘制：优先命中当前缓存位图；重算期间保留上一帧位图防闪烁
                        let bmp_opt = match self.diagram_cache.get(cache_key) {
                            Some(DiagramCacheEntry::Ready(b, pl)) => Some((b, *pl)),
                            _ => last_ready_block
                                .as_ref()
                                .and_then(|bid| self.diagram_last_ready.get(bid))
                                .map(|(b, pl)| (b, *pl)),
                        };
                        let body_y = r.y + hdr_h + 10.0;
                        let body_h = (r.h - hdr_h - 20.0).max(20.0);
                        if let Some((bmp, pl)) = bmp_opt {
                            let draw_paper = pl || *prefer_light_paper;
                            let bw = bmp.logical_w.min((r.w - 24.0).max(20.0));
                            let scale = bw / bmp.logical_w.max(1.0);
                            let bh = (bmp.logical_h * scale).min(body_h.max(bmp.logical_h * scale));
                            let bx = r.x + ((r.w - bw) * 0.5).max(12.0);
                            let by = body_y + ((body_h - bh) * 0.5).max(0.0);
                            if draw_paper && dark {
                                let pr = Rect::new(bx - 10.0, by - 8.0, bw + 20.0, bh + 16.0);
                                frame.rounded(pr, 6.0, Color::hex(0xFFFDF8));
                            }
                            frame.pixels_scaled(
                                Rect::new(bx, by, bw, bh),
                                bmp.width,
                                bmp.height,
                                &bmp.rgba,
                                rect,
                            );
                        } else if let Some(err) = err_msg {
                            let ef = Font::ui(12.0);
                            let line = format!("渲染提示：{err}");
                            let short = if line.chars().count() > 86 {
                                format!("{}…", line.chars().take(84).collect::<String>())
                            } else {
                                line
                            };
                            frame.text_line(
                                ef,
                                (r.x + 14.0, body_y + 22.0),
                                &short,
                                TextDirection::Ltr,
                                Color::hex(0xEF4444),
                                rect,
                            );
                        } else if *is_pending {
                            let pf = Font::ui(12.0);
                            let msg = "正在渲染矢量图表…";
                            let mw = frame.measure_line(pf, msg, TextDirection::Ltr);
                            frame.text_line(
                                pf,
                                (r.x + ((r.w - mw) * 0.5).max(12.0), body_y + body_h * 0.5 + 4.0),
                                msg,
                                TextDirection::Ltr,
                                theme.muted_foreground,
                                rect,
                            );
                        }
                    }
                    DrawDecor::TocCard { rect: tr, items } => {
                        let r = Rect::new(ox + tr.x, oy + tr.y, tr.w, tr.h);
                        frame.rounded(r, 8.0, theme.muted.alpha(if dark { 0.45 } else { 0.55 }));
                        frame.stroke_rounded(r, 8.0, StrokeStyle::new(1.0), theme.border, rect);
                        frame.text_line(
                            Font::ui(11.5).weight(FontWeight::SEMIBOLD),
                            (r.x + 12.0, r.y + 18.0),
                            "📑 目录（点击跳转）",
                            TextDirection::Ltr,
                            theme.muted_foreground,
                            rect,
                        );
                        if items.is_empty() {
                            frame.text_line(
                                Font::ui(12.0),
                                (r.x + 12.0, r.y + 40.0),
                                "暂无标题，插入 H1–H3 后自动生成目录",
                                TextDirection::Ltr,
                                theme.muted_foreground.alpha(0.75),
                                rect,
                            );
                        } else {
                            let tf = Font::ui(12.5);
                            for (ir, lvl, txt) in items {
                                let mr = Rect::new(ox + ir.x, oy + ir.y, ir.w, ir.h);
                                let hovered = self
                                    .pointer_local
                                    .is_some_and(|(px, py)| ir.contains(px, py));
                                if hovered {
                                    frame.rounded(mr, 4.0, theme.accent.alpha(if dark { 0.22 } else { 0.12 }));
                                }
                                let indent = (*lvl as f32 - 1.0).max(0.0) * 14.0;
                                frame.text_line(
                                    tf,
                                    (mr.x + 6.0 + indent, mr.y + 14.5),
                                    txt,
                                    TextDirection::Ltr,
                                    if hovered { theme.accent } else { theme.foreground },
                                    rect,
                                );
                            }
                        }
                    }
                    DrawDecor::CountdownCard {
                        rect: cr,
                        headline,
                        detail,
                    } => {
                        let r = Rect::new(ox + cr.x, oy + cr.y, cr.w, cr.h);
                        let bg = Color::hex(0x4E83FD).alpha(if dark { 0.18 } else { 0.09 });
                        let stroke = Color::hex(0x4E83FD).alpha(if dark { 0.45 } else { 0.28 });
                        frame.rounded(r, 8.0, bg);
                        frame.stroke_rounded(r, 8.0, StrokeStyle::new(1.0), stroke, rect);
                        frame.text_line(
                            Font::ui(15.0).weight(FontWeight::BOLD),
                            (r.x + 14.0, r.y + 25.0),
                            headline,
                            TextDirection::Ltr,
                            theme.accent,
                            rect,
                        );
                        frame.text_line(
                            Font::ui(11.5),
                            (r.x + 14.0, r.y + 44.0),
                            detail,
                            TextDirection::Ltr,
                            theme.muted_foreground,
                            rect,
                        );
                    }
                    DrawDecor::InlineDbCard {
                        rect: dr,
                        title,
                        view_tabs,
                        add_row_rect,
                        inspector_rect,
                        body,
                    } => {
                        paint_inline_db_card(
                            frame,
                            rect,
                            ox,
                            oy,
                            theme,
                            dark,
                            dr,
                            title,
                            view_tabs,
                            *add_row_rect,
                            *inspector_rect,
                            body,
                            self.pointer_local,
                        );
                    }
                    DrawDecor::FoldBadge {
                        rect: fr,
                        label,
                        ..
                    } => {
                        let r = Rect::new(ox + fr.x, oy + fr.y, fr.w, fr.h);
                        draw_pill(
                            frame,
                            r,
                            label,
                            theme.muted.alpha(if dark { 0.85 } else { 0.95 }),
                            theme.border,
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

            // 3. 选区高亮矩形层（视口裁剪，仍保留首选区锚点）
            if has_range_sel {
                for line in &layout.lines {
                    if let Some(sel_range) = self.session.core().range_in(line.block_id, &units) {
                        let s = sel_range.start.max(line.byte_start);
                        let e = sel_range.end.min(line.byte_end);
                        if s < e || (sel_range.start < line.byte_start && sel_range.end > line.byte_end)
                        {
                            let x0 = line.x_for_offset(s);
                            let x1 = line.x_for_offset(e);
                            let sr_local = Rect::new(x0, line.y + 1.0, (x1 - x0).max(5.0), line.h - 2.0);
                            if first_sel_rect.is_none() {
                                first_sel_rect = Some(sr_local);
                            }
                            if line.y + line.h >= cull_top && line.y <= cull_bot {
                                frame.rounded(
                                    Rect::new(ox + sr_local.x, oy + sr_local.y, sr_local.w, sr_local.h),
                                    2.0,
                                    sel_color,
                                );
                            }
                        }
                    }
                }
            }

            // 4. 列表符号、复选框、胶囊、代码块语言标签、提示框 emoji、图片（视口裁剪）
            for decor in &layout.decors {
                let (dy0, dy1) = decor.y_span();
                if dy1 < cull_top || dy0 > cull_bot {
                    continue;
                }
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
                    DrawDecor::CodeCard {
                        rect: cr,
                        lang_label,
                        auto_detected,
                        lang_rect,
                        copy_rect,
                        toggle_rect,
                        toggle_label,
                    } => {
                        // 代码块顶栏分隔线 + 语言下拉角标 + 复制 + 图表切换按钮
                        frame.rect(
                            Rect::new(ox + cr.x + 1.0, oy + cr.y + 26.0, cr.w - 2.0, 1.0),
                            theme.border.alpha(if dark { 0.55 } else { 0.70 }),
                        );
                        let lfont = Font::ui(10.5).weight(FontWeight::MEDIUM);
                        let lr = Rect::new(ox + lang_rect.x, oy + lang_rect.y, lang_rect.w, lang_rect.h);
                        let lbg = if *auto_detected {
                            theme.accent.alpha(if dark { 0.18 } else { 0.08 })
                        } else {
                            theme.surface.alpha(if dark { 0.65 } else { 0.85 })
                        };
                        let lborder = if *auto_detected {
                            theme.accent.alpha(0.45)
                        } else {
                            theme.border
                        };
                        let lfg = if *auto_detected {
                            theme.accent
                        } else {
                            theme.muted_foreground
                        };
                        frame.rounded(lr, 4.0, lbg);
                        frame.stroke_rounded(lr, 4.0, StrokeStyle::new(1.0), lborder, rect);
                        let lm = frame.metrics(lfont);
                        let lbase = lr.y + (lr.h - lm.ascent - lm.descent) * 0.5 + lm.ascent;
                        let lw = frame.measure_line(lfont, lang_label, TextDirection::Ltr);
                        frame.text_line(
                            lfont,
                            (lr.x + (lr.w - lw) * 0.5, lbase),
                            lang_label,
                            TextDirection::Ltr,
                            lfg,
                            rect,
                        );
                        let bfont = Font::ui(11.0);
                        if let (Some(tr), Some(tl)) = (toggle_rect, toggle_label) {
                            let br = Rect::new(ox + tr.x, oy + tr.y, tr.w, tr.h);
                            frame.rounded(br, 4.0, theme.accent.alpha(if dark { 0.22 } else { 0.11 }));
                            let bm = frame.metrics(bfont);
                            let base = br.y + (br.h - bm.ascent - bm.descent) * 0.5 + bm.ascent;
                            let lw = frame.measure_line(bfont, tl, TextDirection::Ltr);
                            frame.text_line(bfont, (br.x + (br.w - lw) * 0.5, base), tl, TextDirection::Ltr, theme.accent, rect);
                        }
                        let cpr = Rect::new(ox + copy_rect.x, oy + copy_rect.y, copy_rect.w, copy_rect.h);
                        frame.rounded(cpr, 4.0, theme.surface.alpha(if dark { 0.65 } else { 0.85 }));
                        frame.stroke_rounded(cpr, 4.0, StrokeStyle::new(1.0), theme.border, rect);
                        let bm = frame.metrics(bfont);
                        let cbase = cpr.y + (cpr.h - bm.ascent - bm.descent) * 0.5 + bm.ascent;
                        let cw = frame.measure_line(bfont, "复制", TextDirection::Ltr);
                        frame.text_line(bfont, (cpr.x + (cpr.w - cw) * 0.5, cbase), "复制", TextDirection::Ltr, theme.muted_foreground, rect);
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
                            let is_remote_disabled = !self.allow_remote_images
                                && crate::remote_image::is_remote_image_url(url);
                            let is_pending =
                                !is_remote_disabled && self.image_cache.is_pending(url);
                            let r = Rect::new(ox + box_rect.x, oy + box_rect.y, box_rect.w, box_rect.h);
                            frame.rounded(
                                r,
                                8.0,
                                theme.muted.alpha(if dark {
                                    if is_pending { 0.42 } else { 0.6 }
                                } else {
                                    if is_pending { 0.65 } else { 0.85 }
                                }),
                            );
                            let dashes = [5.0, 4.0];
                            frame.stroke_rounded(
                                r,
                                8.0,
                                StrokeStyle::new(1.0).dash(&dashes, 0.0),
                                if is_pending {
                                    theme.border
                                } else {
                                    theme.border_strong
                                },
                                rect,
                            );
                            let font = Font::ui(12.5);
                            let m = frame.metrics(font);
                            let label = if is_remote_disabled {
                                "外链图片已禁用（可在设置中开启）".to_string()
                            } else if is_pending {
                                format!("正在加载图片：{}", short_image_name(url))
                            } else {
                                format!("图片未找到：{}", short_image_name(url))
                            };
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
                    DrawDecor::FoldBadge {
                        rect: fr,
                        label,
                        ..
                    } => {
                        let r = Rect::new(ox + fr.x, oy + fr.y, fr.w, fr.h);
                        draw_pill(
                            frame,
                            r,
                            label,
                            theme.muted.alpha(if dark { 0.85 } else { 0.95 }),
                            theme.border,
                            theme.muted_foreground,
                            rect,
                        );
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

            if !self.find_query.is_empty() {
                let matches = &self.find_matches_cache.2;
                for (mi, (bid, bs, be)) in matches.iter().enumerate() {
                    let is_active = mi == self.find_active_idx;
                    let fill = if is_active {
                        Color::hex(0xF59E0B).alpha(if dark { 0.55 } else { 0.45 })
                    } else {
                        Color::hex(0xFACC15).alpha(if dark { 0.30 } else { 0.34 })
                    };
                    for line in &layout.lines {
                        if line.y + line.h < cull_top || line.y > cull_bot {
                            continue;
                        }
                        if line.block_id != *bid {
                            continue;
                        }
                        if *be <= line.byte_start || *bs >= line.byte_end {
                            continue;
                        }
                        let cs = (*bs).max(line.byte_start);
                        let ce = (*be).min(line.byte_end);
                        let x0 = ox + line.x_for_offset(cs);
                        let x1 = ox + line.x_for_offset(ce);
                        if x1 > x0 + 0.5 {
                            frame.rounded(
                                Rect::new(x0, oy + line.y + 2.0, x1 - x0, line.h - 4.0),
                                2.0,
                                fill,
                            );
                        }
                    }
                }
            }
            for wl in &layout.wikilinks {
                if wl.rect.y + wl.rect.h < cull_top || wl.rect.y > cull_bot {
                    continue;
                }
                let wr = Rect::new(ox + wl.rect.x, oy + wl.rect.y, wl.rect.w, wl.rect.h);
                frame.rounded(
                    wr,
                    3.0,
                    theme.accent.alpha(if dark { 0.16 } else { 0.08 }),
                );
                frame.rect(
                    Rect::new(wr.x + 1.0, wr.bottom() - 2.0, (wr.w - 2.0).max(2.0), 1.0),
                    theme.accent.alpha(0.65),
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
                if line.y + line.h < cull_top || line.y > cull_bot {
                    continue;
                }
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
                    let is_eq = seg
                        .marks
                        .inline
                        .as_ref()
                        .and_then(Inline::equation)
                        .is_some();
                    if seg.code_pad {
                        let pill_bg = if is_eq {
                            Color::hex(0x6366F1).alpha(if dark { 0.24 } else { 0.11 })
                        } else {
                            inline_code_bg
                        };
                        frame.rounded(
                            Rect::new(sx - 3.0, oy + line.y + 2.5, draw_w + 6.0, line.h - 5.0),
                            4.0,
                            pill_bg,
                        );
                    }

                    let color = if line.is_todo_done || line.is_muted {
                        theme.muted_foreground
                    } else if let Some(fg) = seg.fg_override {
                        fg
                    } else if is_eq {
                        if dark {
                            Color::hex(0xA5B4FC)
                        } else {
                            Color::hex(0x4338CA)
                        }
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

                    if let Some(ref img_draw) = seg.inline_image {
                        let dr = Rect::new(
                            sx,
                            oy + line.baseline - img_draw.baseline_y,
                            img_draw.w,
                            img_draw.h,
                        );
                        if let Some(decoded) = self.image_cache.get_cached(&img_draw.url) {
                            frame.pixels_scaled(
                                dr,
                                decoded.width,
                                decoded.height,
                                &decoded.rgba,
                                rect,
                            );
                            frame.round_corners(dr, 4.0, canvas_bg);
                            frame.stroke_rounded(
                                dr,
                                4.0,
                                StrokeStyle::new(1.0),
                                theme.border.alpha(0.75),
                                rect,
                            );
                        } else {
                            let is_pending = self.image_cache.is_pending(&img_draw.url);
                            frame.rounded(
                                dr,
                                4.0,
                                theme.muted.alpha(if dark {
                                    if is_pending { 0.45 } else { 0.65 }
                                } else {
                                    if is_pending { 0.7 } else { 0.9 }
                                }),
                            );
                            let dashes = [4.0, 3.0];
                            frame.stroke_rounded(
                                dr,
                                4.0,
                                StrokeStyle::new(1.0).dash(&dashes, 0.0),
                                if is_pending {
                                    theme.border
                                } else {
                                    theme.border_strong
                                },
                                rect,
                            );
                            let pfont = Font::ui(11.0);
                            let pm = frame.metrics(pfont);
                            let label = if is_pending { "加载图片…" } else { "图片未找到" };
                            let tw = frame.measure_line(pfont, label, TextDirection::Ltr);
                            let tx = dr.x + ((dr.w - tw) * 0.5).max(4.0);
                            let ty = dr.y + (dr.h - pm.ascent - pm.descent) * 0.5 + pm.ascent;
                            frame.text_line(
                                pfont,
                                (tx, ty),
                                label,
                                TextDirection::Ltr,
                                theme.muted_foreground,
                                rect,
                            );
                        }
                    } else if let Some(ref eq_draw) = seg.inline_math
                        && let Some(Ok(math_bmp)) = self.math_cache.get(&eq_draw.cache_key)
                    {
                        let bmp = &math_bmp.bitmap;
                        let eq_y = oy + line.baseline - eq_draw.baseline_y;
                        frame.pixels_scaled(
                            Rect::new(sx, eq_y, eq_draw.w, eq_draw.h),
                            bmp.width,
                            bmp.height,
                            &bmp.rgba,
                            rect,
                        );
                    } else {
                        frame.text_line(font, (sx, sy), &seg.text, TextDirection::Ltr, color, rect);
                    }

                    if (seg.marks.underline || seg.marks.link.is_some())
                        && seg.inline_image.is_none()
                    {
                        frame.rect(Rect::new(sx, sy + 2.2, draw_w, 1.0), color);
                    }
                    if (seg.marks.strike || line.is_todo_done) && seg.inline_image.is_none() {
                        let mid_y = sy - font.size * 0.30;
                        frame.rect(Rect::new(sx, mid_y, draw_w, 1.0), color.alpha(0.85));
                    }
                }
            }

            // 7. 左侧 32px 留白区的 `⋮⋮` 块操作句柄与 `▾/▸` 折叠按钮（视口裁剪）
            for b in &layout.blocks {
                if b.y + b.h < cull_top || b.y > cull_bot {
                    continue;
                }
                let show_handle = self.hovered_block == Some(b.block_id)
                    || head.block == b.block_id
                    || self.open_block_menu == Some(b.block_id);
                if let Some(fr) = b.fold_rect
                    && (b.is_folded || show_handle)
                {
                    let fwr = Rect::new(ox + fr.x, oy + fr.y, fr.w, fr.h);
                    let ffont = Font::ui(11.0).weight(FontWeight::BOLD);
                    let glyph = if b.is_folded { "▸" } else { "▾" };
                    frame.text_line(
                        ffont,
                        (fwr.x + 2.0, fwr.y + fwr.h * 0.5 + 4.0),
                        glyph,
                        TextDirection::Ltr,
                        if b.is_folded {
                            theme.accent
                        } else {
                            theme.muted_foreground.alpha(0.75)
                        },
                        rect,
                    );
                }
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
                if b.is_empty_para && !self.read_only {
                    let cx = gr.x + gr.w * 0.5;
                    let cy = gr.y + gr.h * 0.5;
                    frame.rect(Rect::new(cx - 4.5, cy - 0.75, 9.0, 1.5), dot_color);
                    frame.rect(Rect::new(cx - 0.75, cy - 4.5, 1.5, 9.0), dot_color);
                } else {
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
            }

            // 7b. 块拖拽重排插入指示线
            if let Some(drag) = self.dragging_block
                && drag.active
                && let Some((_, _, line_y)) = drag.target
            {
                let lx = ox + GUTTER_W;
                let lw = (rect.w - GUTTER_W - PAD_RIGHT).max(60.0);
                let ly = oy + line_y;
                frame.rect(Rect::new(lx, ly - 1.0, lw, 2.0), theme.accent);
                frame.rounded(Rect::new(lx - 3.0, ly - 3.0, 6.0, 6.0), 3.0, theme.accent);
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

            // 8b. 图片选中框、左右/右下拖拽手柄与宽度角标
            for img in &layout.images {
                let is_sel = self.selected_image == Some(img.block_id)
                    || self
                        .resizing_image
                        .is_some_and(|d| d.block_id == img.block_id);
                let is_hov = self.hovered_image == Some(img.block_id);
                if !is_sel && !is_hov {
                    continue;
                }
                let br = Rect::new(
                    ox + img.box_rect.x,
                    oy + img.box_rect.y,
                    img.box_rect.w,
                    img.box_rect.h,
                );
                frame.stroke_rounded(
                    br,
                    6.0,
                    StrokeStyle::new(if is_sel { 2.0 } else { 1.0 }),
                    if is_sel {
                        theme.accent
                    } else {
                        theme.accent.alpha(0.55)
                    },
                    rect,
                );
                let pill_fill = if is_sel {
                    theme.accent
                } else {
                    theme.muted_foreground.alpha(0.75)
                };
                for h_rect in [img.left_handle, img.right_handle] {
                    let hr = Rect::new(ox + h_rect.x, oy + h_rect.y, h_rect.w, h_rect.h);
                    let pill = Rect::new(hr.x + (hr.w - 5.0) * 0.5, hr.y, 5.0, hr.h);
                    frame.rounded(pill, 2.5, pill_fill);
                    frame.stroke_rounded(
                        pill,
                        2.5,
                        StrokeStyle::new(1.0),
                        Color::hex(0xFFFFFF).alpha(0.85),
                        rect,
                    );
                }
                let cr = Rect::new(
                    ox + img.corner_handle.x,
                    oy + img.corner_handle.y,
                    img.corner_handle.w,
                    img.corner_handle.h,
                );
                frame.rounded(cr, 3.0, Color::hex(0xFFFFFF));
                frame.stroke_rounded(cr, 3.0, StrokeStyle::new(1.8), theme.accent, rect);

                if is_sel {
                    let label = format!("{} px", img.box_rect.w.round() as u32);
                    let font = Font::mono(11.0).weight(FontWeight::MEDIUM);
                    let tw = frame.measure_line(font, &label, TextDirection::Ltr);
                    let m = frame.metrics(font);
                    let bw = tw + 12.0;
                    let badge_r = Rect::new(br.x + 8.0, br.bottom() - 24.0, bw, 18.0);
                    frame.rounded(badge_r, 4.0, Color::hex(0x0F172A).alpha(0.78));
                    let ty = badge_r.y + (badge_r.h - m.ascent - m.descent) * 0.5 + m.ascent;
                    frame.text_line(
                        font,
                        (badge_r.x + 6.0, ty),
                        &label,
                        TextDirection::Ltr,
                        Color::hex(0xFFFFFF),
                        rect,
                    );
                }
            }
        });

        self.caret_rect = computed_caret;
        self.selection_anchor_rect = if has_range_sel { first_sel_rect } else { None };

        // 9. 思源风格浮动层（绘制在正文之上：语言选择器、`/` 下拉菜单、块操作菜单、图片尺寸条、选区格式气泡）
        frame.within(rect, |frame| {
            if let Some(lp) = self.compute_lang_picker_overlay(rect.w) {
                if let Some(picker) = self.open_lang_picker.as_mut() {
                    picker.last_vis_rows = lp.vis_rows.max(1);
                }
                let sel_idx = self
                    .open_lang_picker
                    .as_ref()
                    .map_or(0, |p| p.selected_idx);
                paint_lang_picker_overlay(
                    frame,
                    rect,
                    ox,
                    oy,
                    theme,
                    dark,
                    &lp,
                    sel_idx,
                    self.hovered_lang_picker_idx,
                );
            } else if let Some(slash) = self.compute_slash_overlay(rect.w) {
                self.last_slash_vis_rows = slash.vis_rows.max(1);
                paint_slash_overlay(frame, rect, ox, oy, theme, dark, &slash, self.slash_selected_idx);
            } else if let Some(wl) = self.compute_wikilink_overlay(rect.w) {
                self.last_wikilink_vis_rows = wl.vis_rows.max(1);
                paint_wikilink_overlay(frame, rect, ox, oy, theme, dark, &wl, self.wikilink_selected_idx);
            } else if let Some(bmenu) = self.compute_block_menu_overlay(rect.w) {
                paint_block_menu_overlay(
                    frame,
                    rect,
                    ox,
                    oy,
                    theme,
                    dark,
                    &bmenu,
                    self.hovered_block_menu_idx,
                );
            } else if let Some(ibar) = self.compute_image_toolbar_overlay(rect.w) {
                paint_image_toolbar_overlay(
                    frame,
                    rect,
                    ox,
                    oy,
                    theme,
                    dark,
                    &ibar,
                    self.hovered_img_bar_idx,
                );
            } else if let Some(bubble) = self.compute_selection_bubble(rect.w) {
                let marks = self.session.active_marks();
                let is_todo = self.session.active_block_kind() == Some(RichBlockKind::Todo);
                paint_selection_bubble(
                    frame,
                    rect,
                    ox,
                    oy,
                    theme,
                    dark,
                    &bubble,
                    &marks,
                    is_todo,
                    self.hovered_bubble_idx,
                );
            }
        });
    }
}

// ── 浮动菜单几何与绘制（SiYuan 下拉 / 块菜单 / 选区格式条） ─────────────────

const SLASH_MENU_W: f32 = 286.0;
const SLASH_HEADER_H: f32 = 26.0;
const SLASH_ROW_H: f32 = 30.0;
const SLASH_PAD: f32 = 6.0;
const SLASH_MAX_VISIBLE: usize = 8;

struct SlashOverlayItem {
    rect: Rect,
    abs_idx: usize,
    cmd: SlashCommand,
    label: &'static str,
    shortcut: &'static str,
    category: &'static str,
}

struct SlashOverlayGeom {
    card: Rect,
    query: String,
    items: Vec<SlashOverlayItem>,
    total_count: usize,
    vis_rows: usize,
    scroll_top: usize,
    scrollbar_track: Option<Rect>,
    empty: bool,
}

#[derive(Clone)]
enum BlockMenuAction {
    CopySelection,
    CutSelection,
    PasteText,
    ClearMarks,
    QuickInsertTodo,
    QuickInsertColumns,
    QuickInsertEquation,
    QuickInsertDatabase,
    Turn(BlockId, RichBlockKind),
    FoldToggle(BlockId),
    SetBg(BlockId, Option<&'static str>),
    SetAlign(BlockId, Align),
    SetCodeLang(BlockId, &'static str),
    OpenLangPicker(BlockId),
    SetCallout(BlockId, &'static str),
    CopyBlockText(BlockId),
    MoveUp(BlockId),
    MoveDown(BlockId),
    Duplicate(BlockId),
    InsertParagraphBelow(BlockId),
    AddColumn,
    ExitContainer,
    Delete(BlockId),
}

struct BlockMenuButton {
    rect: Rect,
    label: &'static str,
    action: BlockMenuAction,
    is_grid: bool,
    is_danger: bool,
    swatch_bg: Option<&'static str>,
}

struct BlockMenuGeom {
    card: Rect,
    dividers_y: Vec<f32>,
    buttons: Vec<BlockMenuButton>,
}

#[derive(Clone, Copy)]
enum BubbleAction {
    Bold,
    Italic,
    Underline,
    Strike,
    Code,
    Todo,
    Clear,
    BgColor(Option<&'static str>),
    TextColor(Option<&'static str>),
}

struct BubbleButton {
    rect: Rect,
    label: &'static str,
    action: BubbleAction,
    swatch_kind: Option<(&'static str, bool)>, // (palette_name, is_bg)
}

struct BubbleGeom {
    card: Rect,
    buttons: Vec<BubbleButton>,
}

struct WikiLinkOverlayItem {
    rect: Rect,
    abs_idx: usize,
    label: String,
    target: String,
    is_create: bool,
}

struct WikiLinkOverlayGeom {
    card: Rect,
    query: String,
    items: Vec<WikiLinkOverlayItem>,
    total_count: usize,
    vis_rows: usize,
    scroll_top: usize,
}

#[derive(Clone, Copy)]
enum ImageToolbarAction {
    Pct(f32),
    Reset,
    Step(f32),
    SetAlign(Align),
}

struct ImageToolbarButton {
    rect: Rect,
    label: &'static str,
    action: ImageToolbarAction,
}

struct ImageToolbarGeom {
    block_id: BlockId,
    avail_w: f32,
    card: Rect,
    buttons: Vec<ImageToolbarButton>,
}

impl NoteCanvasState {
    fn compute_image_toolbar_overlay(&self, canvas_w: f32) -> Option<ImageToolbarGeom> {
        if self.resizing_image.is_some() {
            return None;
        }
        let sid = self.selected_image?;
        let img = self
            .layout_cache
            .as_ref()?
            .images
            .iter()
            .find(|im| im.block_id == sid)?;

        const DEFS: [(&str, f32, ImageToolbarAction); 10] = [
            ("25%", 36.0, ImageToolbarAction::Pct(0.25)),
            ("50%", 36.0, ImageToolbarAction::Pct(0.50)),
            ("75%", 36.0, ImageToolbarAction::Pct(0.75)),
            ("100%", 40.0, ImageToolbarAction::Pct(1.0)),
            ("原始", 36.0, ImageToolbarAction::Reset),
            ("−", 22.0, ImageToolbarAction::Step(-40.0)),
            ("+", 22.0, ImageToolbarAction::Step(40.0)),
            ("左", 24.0, ImageToolbarAction::SetAlign(Align::Left)),
            ("中", 24.0, ImageToolbarAction::SetAlign(Align::Center)),
            ("右", 24.0, ImageToolbarAction::SetAlign(Align::Right)),
        ];
        let gap = 3.0;
        let pad = 4.0;
        let card_w = pad * 2.0
            + DEFS.iter().map(|d| d.1).sum::<f32>()
            + gap * (DEFS.len() as f32 - 1.0);
        let card_h = 32.0;
        let (vp_top, vp_bot) = self.visible_viewport;
        let y_above = img.box_rect.y - card_h - 6.0;
        let y_below = img.box_rect.bottom() + 6.0;
        let (x, y) = if y_above >= vp_top + 46.0 {
            (
                img.box_rect.x.clamp(6.0, (canvas_w - card_w - 6.0).max(6.0)),
                y_above,
            )
        } else if img.box_rect.h >= 90.0 {
            (
                (img.box_rect.x + 8.0).clamp(6.0, (canvas_w - card_w - 6.0).max(6.0)),
                img.box_rect.y + 8.0,
            )
        } else if y_below + card_h <= vp_bot - 4.0 {
            (
                img.box_rect.x.clamp(6.0, (canvas_w - card_w - 6.0).max(6.0)),
                y_below,
            )
        } else {
            (
                img.box_rect.x.clamp(6.0, (canvas_w - card_w - 6.0).max(6.0)),
                (img.box_rect.y + 8.0).clamp(vp_top + 4.0, (vp_bot - card_h - 4.0).max(vp_top + 4.0)),
            )
        };
        let mut bx = x + pad;
        let mut buttons = Vec::with_capacity(DEFS.len());
        for (label, bw, action) in DEFS {
            buttons.push(ImageToolbarButton {
                rect: Rect::new(bx, y + pad, bw, card_h - pad * 2.0),
                label,
                action,
            });
            bx += bw + gap;
        }
        Some(ImageToolbarGeom {
            block_id: sid,
            avail_w: img.avail_w,
            card: Rect::new(x, y, card_w, card_h),
            buttons,
        })
    }

    fn apply_image_toolbar_action(
        &mut self,
        block_id: BlockId,
        action: ImageToolbarAction,
        avail_w: f32,
    ) -> bool {
        let max_w = avail_w.max(MIN_IMG_WIDTH);
        match action {
            ImageToolbarAction::Pct(pct) => {
                let target = (max_w * pct).clamp(MIN_IMG_WIDTH, max_w).round();
                self.session.set_image_width(block_id, Some(target))
            }
            ImageToolbarAction::Reset => self.session.set_image_width(block_id, None),
            ImageToolbarAction::Step(delta) => {
                let cur = self
                    .image_rect_of(block_id)
                    .map_or(max_w * 0.5, |r| r.w);
                let target = (cur + delta).clamp(MIN_IMG_WIDTH, max_w).round();
                self.session.set_image_width(block_id, Some(target))
            }
            ImageToolbarAction::SetAlign(align) => {
                self.session.set_block_align(block_id, align);
                true
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_image_toolbar_overlay(
    frame: &mut Frame<'_>,
    clip: Rect,
    ox: f32,
    oy: f32,
    theme: &Theme,
    dark: bool,
    bar: &ImageToolbarGeom,
    hovered_idx: Option<usize>,
) {
    let card = Rect::new(ox + bar.card.x, oy + bar.card.y, bar.card.w, bar.card.h);
    paint_float_card(frame, card, 7.0, theme, dark);
    let font = Font::ui(11.5).weight(FontWeight::MEDIUM);
    for (idx, btn) in bar.buttons.iter().enumerate() {
        let r = Rect::new(ox + btn.rect.x, oy + btn.rect.y, btn.rect.w, btn.rect.h);
        let is_hover = hovered_idx == Some(idx);
        if is_hover {
            frame.rounded(r, 5.0, theme.accent.alpha(if dark { 0.25 } else { 0.14 }));
        }
        let fg = if is_hover {
            theme.accent
        } else {
            theme.foreground
        };
        let lw = frame.measure_line(font, btn.label, TextDirection::Ltr);
        frame.text_line(
            font,
            (r.x + (r.w - lw) * 0.5, r.y + r.h * 0.5 + 4.0),
            btn.label,
            TextDirection::Ltr,
            fg,
            clip,
        );
    }
}

fn slash_cmd_icon(cmd: SlashCommand) -> &'static str {
    match cmd {
        SlashCommand::Paragraph => "T",
        SlashCommand::Heading1 => "H1",
        SlashCommand::Heading2 => "H2",
        SlashCommand::Heading3 => "H3",
        SlashCommand::Todo => "☐",
        SlashCommand::Bullet => "•",
        SlashCommand::Ordered => "1.",
        SlashCommand::Toggle => "▸",
        SlashCommand::Quote => ">",
        SlashCommand::Callout => "!",
        SlashCommand::Code => "</>",
        SlashCommand::Mermaid => "◇",
        SlashCommand::Graphviz => "◈",
        SlashCommand::PlantUml => "▤",
        SlashCommand::Svgbob => "▦",
        SlashCommand::D2 => "◰",
        SlashCommand::Dbml => "⛁",
        SlashCommand::WaveDrom => "∿",
        SlashCommand::ECharts => "📊",
        SlashCommand::VegaLite => "📈",
        SlashCommand::Chart => "◔",
        SlashCommand::StaffMusic => "♪",
        SlashCommand::Equation => "∑",
        SlashCommand::InlineEquation => "ƒx",
        SlashCommand::Database => "⊞",
        SlashCommand::Kanban => "◫",
        SlashCommand::Table => "田",
        SlashCommand::Columns2 => "栏",
        SlashCommand::Columns3 => "3栏",
        SlashCommand::Columns4 => "4栏",
        SlashCommand::AddColumn => "+栏",
        SlashCommand::Toc => "目录",
        SlashCommand::Divider => "—",
        SlashCommand::Countdown => "⏳",
        SlashCommand::TimeEntry => "⏱",
        SlashCommand::Image => "图",
    }
}

const LANG_PICKER_W: f32 = 236.0;
const LANG_PICKER_PAD: f32 = 6.0;
const LANG_PICKER_SEARCH_H: f32 = 28.0;
const LANG_PICKER_ROW_H: f32 = 26.0;
const LANG_PICKER_MAX_VISIBLE: usize = 10;

struct LangPickerItem {
    token: String,
    label: String,
    hint: String,
    is_current: bool,
}

struct LangPickerOverlayItem {
    rect: Rect,
    abs_idx: usize,
    token: String,
    label: String,
    hint: String,
    is_current: bool,
}

struct LangPickerOverlayGeom {
    block_id: BlockId,
    card: Rect,
    search_rect: Rect,
    query: String,
    items: Vec<LangPickerOverlayItem>,
    total_count: usize,
    vis_rows: usize,
    scroll_top: usize,
    scrollbar_track: Option<Rect>,
}

/// 下拉菜单定位：只要下方还有可读空间（>= min_rows 行）就始终保持在光标**下方**，
/// 通过收缩可见行数避免在空间尚充足时突然跳到光标上方；先按整行高度取整再计算
/// 上浮 `y`，确保上方定位时与光标之间严格保持 `6px` 间距。
#[allow(clippy::too_many_arguments)]
fn place_dropdown_below_or_above(
    anchor_top: f32,
    anchor_bottom: f32,
    total_count: usize,
    chrome_h: f32,
    row_h: f32,
    max_visible: usize,
    vis_top: f32,
    vis_bottom: f32,
) -> (f32, usize, f32) {
    let gap = 6.0;
    let ideal_rows = total_count.clamp(1, max_visible);
    let min_rows = ideal_rows.min(3);
    let ideal_h = chrome_h + ideal_rows as f32 * row_h;
    let min_h = chrome_h + min_rows as f32 * row_h;
    let room_below = (vis_bottom - anchor_bottom - gap - 4.0).max(0.0);
    let room_above = (anchor_top - vis_top - gap - 4.0).max(0.0);

    let (below, avail_h) = if room_below >= ideal_h {
        (true, ideal_h)
    } else if room_below >= min_h || room_below >= room_above {
        (true, room_below.min(ideal_h))
    } else {
        (false, room_above.min(ideal_h))
    };

    let vis_rows = if total_count == 0 {
        1
    } else {
        (((avail_h - chrome_h) / row_h).floor() as usize).clamp(1, ideal_rows)
    };
    let menu_h = chrome_h + vis_rows as f32 * row_h;
    let y = if below {
        anchor_bottom + gap
    } else {
        (anchor_top - gap - menu_h).max(vis_top + 4.0)
    };
    (y, vis_rows, menu_h)
}

fn place_vertical_float(
    anchor_top: f32,
    anchor_bottom: f32,
    menu_h: f32,
    vis_top: f32,
    vis_bottom: f32,
    prefer_above: bool,
) -> f32 {
    let gap = 6.0;
    let room_below = (vis_bottom - anchor_bottom - gap).max(0.0);
    let room_above = (anchor_top - vis_top - gap).max(0.0);
    let y = if prefer_above {
        if room_above >= menu_h || room_above >= room_below {
            anchor_top - gap - menu_h
        } else {
            anchor_bottom + gap
        }
    } else if room_below >= menu_h || room_below >= room_above {
        anchor_bottom + gap
    } else {
        anchor_top - gap - menu_h
    };
    let min_y = vis_top + 4.0;
    let max_y = (vis_bottom - menu_h - 4.0).max(min_y);
    y.clamp(min_y, max_y)
}

fn paint_float_card(frame: &mut Frame<'_>, card: Rect, radius: f32, theme: &Theme, dark: bool) {
    let outer_shadow = Color::hex(0x000000).alpha(if dark { 0.28 } else { 0.06 });
    let inner_shadow = Color::hex(0x000000).alpha(if dark { 0.36 } else { 0.10 });
    frame.rounded(
        Rect::new(card.x + 2.0, card.y + 6.0, card.w, card.h),
        radius,
        outer_shadow,
    );
    frame.rounded(
        Rect::new(card.x, card.y + 2.0, card.w, card.h),
        radius,
        inner_shadow,
    );
    let bg = if dark {
        theme.surface.mix(Color::hex(0xFFFFFF), 0.04)
    } else {
        theme.surface
    };
    frame.rounded(card, radius, bg);
    frame.stroke_rounded(
        card,
        radius,
        StrokeStyle::new(1.0),
        if dark {
            theme.border.mix(Color::hex(0xFFFFFF), 0.12)
        } else {
            theme.border
        },
        Rect::new(card.x - 1.0, card.y - 1.0, card.w + 2.0, card.h + 2.0),
    );
}

impl NoteCanvasState {
    fn compute_slash_overlay(&self, canvas_w: f32) -> Option<SlashOverlayGeom> {
        let (bid, slash_at, query) = self.session.slash_query()?;
        if self.slash_dismissed_at == Some((bid, slash_at)) {
            return None;
        }
        let all_items = slash_items(&query);
        let total_count = all_items.len();
        let chrome_h = SLASH_PAD * 2.0 + SLASH_HEADER_H;
        let (vis_top, vis_bottom) = self.visible_viewport;
        let anchor = self.anchor_rect_for_pos(Pos::new(bid, slash_at));
        let max_x = (canvas_w - SLASH_MENU_W - 12.0).max(GUTTER_W);
        let x = anchor.x.clamp(GUTTER_W, max_x);
        let (y, vis_rows, menu_h) = place_dropdown_below_or_above(
            anchor.y,
            anchor.y + anchor.h,
            total_count,
            chrome_h,
            SLASH_ROW_H,
            SLASH_MAX_VISIBLE,
            vis_top,
            vis_bottom,
        );
        let card = Rect::new(x, y, SLASH_MENU_W, menu_h);

        let max_top = total_count.saturating_sub(vis_rows);
        let scroll_top = self.slash_scroll_top.min(max_top);
        let has_scroll = total_count > vis_rows;
        let row_w = SLASH_MENU_W - SLASH_PAD * 2.0 - if has_scroll { 10.0 } else { 0.0 };
        let items = all_items
            .into_iter()
            .enumerate()
            .skip(scroll_top)
            .take(vis_rows)
            .enumerate()
            .map(|(slot, (abs_idx, item))| SlashOverlayItem {
                rect: Rect::new(
                    x + SLASH_PAD,
                    y + SLASH_PAD + SLASH_HEADER_H + slot as f32 * SLASH_ROW_H,
                    row_w,
                    SLASH_ROW_H - 2.0,
                ),
                abs_idx,
                cmd: item.cmd,
                label: item.label,
                shortcut: item.shortcut.trim(),
                category: item.category,
            })
            .collect();
        let scrollbar_track = has_scroll.then(|| {
            Rect::new(
                card.x + card.w - 10.0,
                card.y + SLASH_PAD + SLASH_HEADER_H,
                8.0,
                (vis_rows as f32 * SLASH_ROW_H - 4.0).max(20.0),
            )
        });

        Some(SlashOverlayGeom {
            card,
            query,
            items,
            total_count,
            vis_rows,
            scroll_top,
            scrollbar_track,
            empty: total_count == 0,
        })
    }

    fn filtered_wikilink_items(&self, query: &str) -> Vec<(String, String, bool)> {
        let q_trim = query.trim();
        {
            let cache = self.wikilink_filter_cache.borrow();
            if cache.0 == self.wikilink_candidates_rev && cache.1 == q_trim {
                return cache.2.clone();
            }
        }
        let pq = crate::state::ParsedQuery::parse(q_trim);
        let need_pinyin = pq.term_can_pinyin.iter().any(|&b| b);
        if need_pinyin {
            let mut sp_cache = self.wikilink_spellings_cache.borrow_mut();
            if sp_cache.0 != self.wikilink_candidates_rev {
                sp_cache.1 = self
                    .wikilink_candidates
                    .iter()
                    .map(|(_, title, _)| kejian_notes::fdl_core::spell::spelling(title))
                    .collect();
                sp_cache.0 = self.wikilink_candidates_rev;
            }
        }
        let sp_cache_borrow = if need_pinyin {
            Some(self.wikilink_spellings_cache.borrow())
        } else {
            None
        };
        let q_lower = q_trim.to_lowercase();
        let mut out = Vec::with_capacity(25);
        let mut exact = false;
        for (idx, (_, title, title_lower)) in self.wikilink_candidates.iter().enumerate() {
            if !q_lower.is_empty() && !exact && title_lower == &q_lower {
                exact = true;
            }
            if out.len() < 24 {
                let matched = if pq.is_empty() {
                    true
                } else {
                    let sp = sp_cache_borrow
                        .as_ref()
                        .and_then(|c| c.1.get(idx))
                        .and_then(|o| o.as_ref());
                    pq.matches_text(title_lower, sp)
                };
                if matched {
                    out.push((title.clone(), title.clone(), false));
                }
            }
            if out.len() >= 24 && (q_lower.is_empty() || exact) {
                break;
            }
        }
        if !q_trim.is_empty() && !exact {
            out.push((
                q_trim.to_string(),
                format!("+ 新建并链接「{q_trim}」"),
                true,
            ));
        }
        *self.wikilink_filter_cache.borrow_mut() =
            (self.wikilink_candidates_rev, q_trim.to_string(), out.clone());
        out
    }

    fn compute_wikilink_overlay(&self, canvas_w: f32) -> Option<WikiLinkOverlayGeom> {
        let (bid, open_at, query) = self.session.wikilink_query()?;
        if self.wikilink_dismissed_at == Some((bid, open_at)) || self.slash_menu_visible() {
            return None;
        }
        let all_items = self.filtered_wikilink_items(&query);
        let total_count = all_items.len();
        let menu_w = 264.0;
        let chrome_h = SLASH_PAD * 2.0 + SLASH_HEADER_H;
        let (vis_top, vis_bottom) = self.visible_viewport;
        let anchor = self.anchor_rect_for_pos(Pos::new(bid, open_at));
        let max_x = (canvas_w - menu_w - 12.0).max(GUTTER_W);
        let x = anchor.x.clamp(GUTTER_W, max_x);
        let (y, vis_rows, menu_h) = place_dropdown_below_or_above(
            anchor.y,
            anchor.y + anchor.h,
            total_count,
            chrome_h,
            SLASH_ROW_H,
            SLASH_MAX_VISIBLE,
            vis_top,
            vis_bottom,
        );
        let card = Rect::new(x, y, menu_w, menu_h);

        let max_top = total_count.saturating_sub(vis_rows);
        let scroll_top = self.wikilink_scroll_top.min(max_top);
        let row_w = menu_w - SLASH_PAD * 2.0;
        let items = all_items
            .into_iter()
            .enumerate()
            .skip(scroll_top)
            .take(vis_rows)
            .enumerate()
            .map(|(slot, (abs_idx, (target, label, is_create)))| WikiLinkOverlayItem {
                rect: Rect::new(
                    x + SLASH_PAD,
                    y + SLASH_PAD + SLASH_HEADER_H + slot as f32 * SLASH_ROW_H,
                    row_w,
                    SLASH_ROW_H - 2.0,
                ),
                abs_idx,
                label,
                target,
                is_create,
            })
            .collect();

        Some(WikiLinkOverlayGeom {
            card,
            query,
            items,
            total_count,
            vis_rows,
            scroll_top,
        })
    }

    fn filtered_code_lang_items(
        &self,
        bid: BlockId,
        query: &str,
        detected_cached: Option<&str>,
    ) -> Vec<LangPickerItem> {
        let raw_lang = match self.session.core().block(bid) {
            Some(b) => match &b.kind {
                BlockKind::Code { lang, .. } => lang.trim().to_string(),
                _ => String::new(),
            },
            None => String::new(),
        };
        let detected = detected_cached;
        let q_trim = query.trim();
        let q_lower = q_trim.to_lowercase();
        let cur_label = code_lang_display_label(&raw_lang);
        let mut out: Vec<LangPickerItem> = Vec::new();
        let mut has_exact_token = false;

        for opt in CODE_LANG_OPTIONS {
            if !q_lower.is_empty() {
                let matched = opt.token.to_ascii_lowercase().contains(&q_lower)
                    || opt.label.to_lowercase().contains(&q_lower)
                    || opt.category.to_lowercase().contains(&q_lower)
                    || opt.aliases.to_lowercase().contains(&q_lower);
                if !matched {
                    continue;
                }
            }
            if !q_trim.is_empty() && opt.token.eq_ignore_ascii_case(q_trim) {
                has_exact_token = true;
            }
            let is_current = if opt.token.is_empty() {
                is_auto_code_lang(&raw_lang)
            } else if opt.token == "none" {
                is_explicit_plain_lang(&raw_lang)
            } else {
                raw_lang.eq_ignore_ascii_case(opt.token)
                    || (!is_auto_code_lang(&raw_lang)
                        && !is_explicit_plain_lang(&raw_lang)
                        && cur_label.eq_ignore_ascii_case(&code_lang_display_label(opt.token)))
            };
            let hint = if opt.token.is_empty() {
                match detected {
                    Some(d) => format!("当前: {}", code_lang_display_label(d)),
                    None => "自动".to_string(),
                }
            } else if opt.token == "none" {
                "禁用高亮".to_string()
            } else {
                opt.token.to_string()
            };
            out.push(LangPickerItem {
                token: opt.token.to_string(),
                label: opt.label.to_string(),
                hint,
                is_current,
            });
        }

        if !q_trim.is_empty() && !has_exact_token {
            out.push(LangPickerItem {
                token: q_trim.to_string(),
                label: format!("使用自定义语言 \"{q_trim}\""),
                hint: "自定义".to_string(),
                is_current: raw_lang.eq_ignore_ascii_case(q_trim),
            });
        }
        out
    }

    fn compute_lang_picker_overlay(&self, canvas_w: f32) -> Option<LangPickerOverlayGeom> {
        let picker = self.open_lang_picker.as_ref()?;
        let all_items = self.filtered_code_lang_items(
            picker.block_id,
            &picker.query,
            picker.detected_lang.as_deref(),
        );
        let total_count = all_items.len();
        let (vis_top, vis_bottom) = self.visible_viewport;
        let chrome_h = LANG_PICKER_PAD * 2.0 + LANG_PICKER_SEARCH_H + 4.0;
        let max_x = (canvas_w - LANG_PICKER_W - 12.0).max(GUTTER_W);
        let x = picker.anchor_x.clamp(GUTTER_W, max_x);
        let (y, vis_rows, menu_h) = place_dropdown_below_or_above(
            picker.anchor_top,
            picker.anchor_bottom,
            total_count.max(1),
            chrome_h,
            LANG_PICKER_ROW_H,
            LANG_PICKER_MAX_VISIBLE,
            vis_top,
            vis_bottom,
        );
        let card = Rect::new(x, y, LANG_PICKER_W, menu_h);
        let search_rect = Rect::new(
            x + LANG_PICKER_PAD,
            y + LANG_PICKER_PAD,
            LANG_PICKER_W - LANG_PICKER_PAD * 2.0,
            LANG_PICKER_SEARCH_H - 4.0,
        );
        let has_scroll = total_count > vis_rows;
        let max_top = total_count.saturating_sub(vis_rows);
        let scroll_top = picker.scroll_top.min(max_top);
        let sb_w = if has_scroll { 8.0 } else { 0.0 };
        let row_w = LANG_PICKER_W - LANG_PICKER_PAD * 2.0 - sb_w;
        let list_y = y + LANG_PICKER_PAD + LANG_PICKER_SEARCH_H + 4.0;
        let items = all_items
            .into_iter()
            .enumerate()
            .skip(scroll_top)
            .take(vis_rows)
            .enumerate()
            .map(|(slot, (abs_idx, it))| LangPickerOverlayItem {
                rect: Rect::new(
                    x + LANG_PICKER_PAD,
                    list_y + slot as f32 * LANG_PICKER_ROW_H,
                    row_w,
                    LANG_PICKER_ROW_H - 2.0,
                ),
                abs_idx,
                token: it.token,
                label: it.label,
                hint: it.hint,
                is_current: it.is_current,
            })
            .collect();
        let scrollbar_track = has_scroll.then(|| {
            Rect::new(
                x + LANG_PICKER_W - LANG_PICKER_PAD - 6.0,
                list_y,
                6.0,
                (vis_rows as f32 * LANG_PICKER_ROW_H - 2.0).max(20.0),
            )
        });
        Some(LangPickerOverlayGeom {
            block_id: picker.block_id,
            card,
            search_rect,
            query: picker.query.clone(),
            items,
            total_count,
            vis_rows,
            scroll_top,
            scrollbar_track,
        })
    }

    fn compute_block_menu_overlay(&self, canvas_w: f32) -> Option<BlockMenuGeom> {
        let bid = self.open_block_menu?;
        if self.slash_menu_visible() || self.wikilink_menu_visible() {
            return None;
        }
        let gutter = self
            .layout_cache
            .as_ref()?
            .blocks
            .iter()
            .find(|b| b.block_id == bid)?
            .gutter_rect;

        let blk_ref = self.session.core().block(bid);
        let is_code = blk_ref.is_some_and(|b| matches!(b.kind, BlockKind::Code { .. }));
        let is_callout = blk_ref.is_some_and(|b| matches!(b.kind, BlockKind::Callout { .. }));
        let is_folded = blk_ref.is_some_and(|b| b.folded);
        let in_grid = self.session.active_grid_info().is_some();
        let in_container = self.session.in_container_or_code();
        let extra_rows = usize::from(in_grid) + usize::from(in_container);

        let menu_w = 224.0;
        let pad = 6.0;
        let grid_h = 24.0;
        let swatch_h = 22.0;
        let row_h = 25.0;
        let div_gap = 7.0;
        let extra_ctx_h = if is_code {
            grid_h * 4.0 + row_h + 11.0
        } else if is_callout {
            grid_h + 5.0
        } else {
            0.0
        };
        let align_row_h = grid_h + 2.0;
        let quick_rows_h = grid_h * 2.0 + 4.0 + div_gap;
        let menu_h = pad * 2.0
            + quick_rows_h
            + grid_h * 2.0
            + 4.0
            + div_gap
            + swatch_h
            + 4.0
            + align_row_h
            + extra_ctx_h
            + div_gap
            + row_h * (6.0 + extra_rows as f32)
            + div_gap
            + row_h;

        let (vis_top, vis_bottom) = self.visible_viewport;
        let max_x = (canvas_w - menu_w - 12.0).max(GUTTER_W);
        let (x, y) = if let Some((rx, ry)) = self.open_block_menu_pos {
            (
                rx.clamp(GUTTER_W, max_x),
                place_vertical_float(ry, ry + 4.0, menu_h, vis_top, vis_bottom, false),
            )
        } else {
            (
                (gutter.x + gutter.w + 6.0).clamp(GUTTER_W, max_x),
                place_vertical_float(gutter.y, gutter.y + gutter.h, menu_h, vis_top, vis_bottom, false),
            )
        };
        let card = Rect::new(x, y, menu_w, menu_h);

        let mut buttons = Vec::with_capacity(34);
        let mut cy = y + pad;
        let q4_w = (menu_w - pad * 2.0 - 9.0) / 4.0;
        let clip_ops: [(&'static str, BlockMenuAction); 4] = [
            ("复制", BlockMenuAction::CopySelection),
            ("剪切", BlockMenuAction::CutSelection),
            ("粘贴", BlockMenuAction::PasteText),
            ("清格式", BlockMenuAction::ClearMarks),
        ];
        for (i, (label, action)) in clip_ops.into_iter().enumerate() {
            buttons.push(BlockMenuButton {
                rect: Rect::new(x + pad + i as f32 * (q4_w + 3.0), cy, q4_w, grid_h),
                label,
                action,
                is_grid: true,
                is_danger: false,
                swatch_bg: None,
            });
        }
        cy += grid_h + 4.0;
        let quick_ops: [(&'static str, BlockMenuAction); 4] = [
            ("+待办", BlockMenuAction::QuickInsertTodo),
            ("+多栏", BlockMenuAction::QuickInsertColumns),
            ("+公式", BlockMenuAction::QuickInsertEquation),
            ("+数据表", BlockMenuAction::QuickInsertDatabase),
        ];
        for (i, (label, action)) in quick_ops.into_iter().enumerate() {
            buttons.push(BlockMenuButton {
                rect: Rect::new(x + pad + i as f32 * (q4_w + 3.0), cy, q4_w, grid_h),
                label,
                action,
                is_grid: true,
                is_danger: false,
                swatch_bg: None,
            });
        }
        cy += grid_h;
        let div0 = cy + 3.5;
        cy += div_gap;

        let cell_w = (menu_w - pad * 2.0 - 8.0) / 3.0;
        let turns: [(&'static str, RichBlockKind); 6] = [
            ("正文", RichBlockKind::Paragraph),
            ("H1", RichBlockKind::Heading(1)),
            ("H2", RichBlockKind::Heading(2)),
            ("待办", RichBlockKind::Todo),
            ("引用", RichBlockKind::Quote),
            ("代码", RichBlockKind::Code(String::new())),
        ];
        for (i, (label, kind)) in turns.into_iter().enumerate() {
            let col = (i % 3) as f32;
            let row = (i / 3) as f32;
            buttons.push(BlockMenuButton {
                rect: Rect::new(
                    x + pad + col * (cell_w + 4.0),
                    cy + row * (grid_h + 4.0),
                    cell_w,
                    grid_h,
                ),
                label,
                action: BlockMenuAction::Turn(bid, kind),
                is_grid: true,
                is_danger: false,
                swatch_bg: None,
            });
        }
        cy += grid_h * 2.0 + 4.0;
        let div1 = cy + 4.5;
        cy += div_gap;

        // 块级背景色板（思源风格）
        const BG_SWATCHES: [(&str, Option<&str>); 7] = [
            ("无", None),
            ("灰", Some("light-gray")),
            ("蓝", Some("light-blue")),
            ("绿", Some("light-green")),
            ("黄", Some("light-yellow")),
            ("红", Some("light-red")),
            ("紫", Some("light-purple")),
        ];
        let sw_w = (menu_w - pad * 2.0 - 6.0 * 3.0) / 7.0;
        for (i, (label, col_opt)) in BG_SWATCHES.into_iter().enumerate() {
            buttons.push(BlockMenuButton {
                rect: Rect::new(x + pad + i as f32 * (sw_w + 3.0), cy, sw_w, swatch_h),
                label,
                action: BlockMenuAction::SetBg(bid, col_opt),
                is_grid: true,
                is_danger: false,
                swatch_bg: col_opt,
            });
        }
        cy += swatch_h + 4.0;

        // 水平对齐快捷行
        let aw = (menu_w - pad * 2.0 - 2.0 * 4.0) / 3.0;
        for (i, (lbl, al)) in [
            ("左对齐", Align::Left),
            ("居中", Align::Center),
            ("右对齐", Align::Right),
        ]
        .into_iter()
        .enumerate()
        {
            buttons.push(BlockMenuButton {
                rect: Rect::new(x + pad + i as f32 * (aw + 4.0), cy, aw, grid_h - 2.0),
                label: lbl,
                action: BlockMenuAction::SetAlign(bid, al),
                is_grid: true,
                is_danger: false,
                swatch_bg: None,
            });
        }
        cy += align_row_h;

        if is_code {
            const LANG_ROWS: [[(&str, &str); 5]; 4] = [
                [
                    ("rs", "rust"),
                    ("py", "python"),
                    ("ts", "typescript"),
                    ("js", "javascript"),
                    ("go", "go"),
                ],
                [
                    ("sql", "sql"),
                    ("sh", "bash"),
                    ("json", "json"),
                    ("toml", "toml"),
                    ("yaml", "yaml"),
                ],
                [
                    ("mmd", "mermaid"),
                    ("dot", "dot"),
                    ("puml", "plantuml"),
                    ("bob", "svgbob"),
                    ("d2", "d2"),
                ],
                [
                    ("dbml", "dbml"),
                    ("echart", "echarts"),
                    ("vega", "vega-lite"),
                    ("chart", "chart"),
                    ("五线谱", "abc"),
                ],
            ];
            let lw = (menu_w - pad * 2.0 - 4.0 * 3.0) / 5.0;
            for row in LANG_ROWS {
                for (i, (lbl, lang)) in row.into_iter().enumerate() {
                    buttons.push(BlockMenuButton {
                        rect: Rect::new(x + pad + i as f32 * (lw + 3.0), cy + 2.0, lw, grid_h - 2.0),
                        label: lbl,
                        action: BlockMenuAction::SetCodeLang(bid, lang),
                        is_grid: true,
                        is_danger: false,
                        swatch_bg: None,
                    });
                }
                cy += grid_h + 2.0;
            }
            buttons.push(BlockMenuButton {
                rect: Rect::new(x + pad, cy + 1.0, menu_w - pad * 2.0, row_h - 2.0),
                label: "更多语言…",
                action: BlockMenuAction::OpenLangPicker(bid),
                is_grid: false,
                is_danger: false,
                swatch_bg: None,
            });
            cy += row_h + 3.0;
        } else if is_callout {
            const TYPES: [(&str, &str); 4] = [
                ("💡", "tip"),
                ("📝", "note"),
                ("⚠️", "warning"),
                ("❗", "important"),
            ];
            let tw = (menu_w - pad * 2.0 - 3.0 * 4.0) / 4.0;
            for (i, (lbl, ty)) in TYPES.into_iter().enumerate() {
                buttons.push(BlockMenuButton {
                    rect: Rect::new(x + pad + i as f32 * (tw + 4.0), cy + 2.0, tw, grid_h - 2.0),
                    label: lbl,
                    action: BlockMenuAction::SetCallout(bid, ty),
                    is_grid: true,
                    is_danger: false,
                    swatch_bg: None,
                });
            }
            cy += grid_h + 6.0;
        }

        let div2 = cy + 4.5;
        cy += div_gap;

        for (label, action) in [
            (
                if is_folded { "展开内容" } else { "折叠内容" },
                BlockMenuAction::FoldToggle(bid),
            ),
            ("复制块文本", BlockMenuAction::CopyBlockText(bid)),
            ("上移一块", BlockMenuAction::MoveUp(bid)),
            ("下移一块", BlockMenuAction::MoveDown(bid)),
            ("复制块", BlockMenuAction::Duplicate(bid)),
            ("下方插段", BlockMenuAction::InsertParagraphBelow(bid)),
        ] {
            buttons.push(BlockMenuButton {
                rect: Rect::new(x + pad, cy, menu_w - pad * 2.0, row_h - 2.0),
                label,
                action,
                is_grid: false,
                is_danger: false,
                swatch_bg: None,
            });
            cy += row_h;
        }
        if in_grid {
            buttons.push(BlockMenuButton {
                rect: Rect::new(x + pad, cy, menu_w - pad * 2.0, row_h - 2.0),
                label: "增加一栏",
                action: BlockMenuAction::AddColumn,
                is_grid: false,
                is_danger: false,
                swatch_bg: None,
            });
            cy += row_h;
        }
        if in_container {
            buttons.push(BlockMenuButton {
                rect: Rect::new(x + pad, cy, menu_w - pad * 2.0, row_h - 2.0),
                label: "跳出容器块 (⌃↵)",
                action: BlockMenuAction::ExitContainer,
                is_grid: false,
                is_danger: false,
                swatch_bg: None,
            });
            cy += row_h;
        }
        let div3 = cy + 4.5;
        cy += div_gap;

        buttons.push(BlockMenuButton {
            rect: Rect::new(x + pad, cy, menu_w - pad * 2.0, row_h - 2.0),
            label: "删除块",
            action: BlockMenuAction::Delete(bid),
            is_grid: false,
            is_danger: true,
            swatch_bg: None,
        });

        Some(BlockMenuGeom {
            card,
            dividers_y: vec![div0, div1, div2, div3],
            buttons,
        })
    }

    fn compute_selection_bubble(&self, canvas_w: f32) -> Option<BubbleGeom> {
        if !self.has_text_selection()
            || self.open_lang_picker.is_some()
            || self.slash_menu_visible()
            || self.wikilink_menu_visible()
            || self.open_block_menu.is_some()
        {
            return None;
        }
        let sel = self.selection_anchor_rect?;
        let bubble_w = 274.0;
        let bubble_h = 62.0;
        let (vis_top, vis_bottom) = self.visible_viewport;
        let max_x = (canvas_w - bubble_w - 12.0).max(GUTTER_W);
        let x = sel.x.clamp(GUTTER_W, max_x);
        let y = place_vertical_float(sel.y, sel.y + sel.h, bubble_h, vis_top, vis_bottom, true);
        let card = Rect::new(x, y, bubble_w, bubble_h);

        let items = [
            ("B", BubbleAction::Bold, 30.0),
            ("I", BubbleAction::Italic, 30.0),
            ("U", BubbleAction::Underline, 30.0),
            ("S", BubbleAction::Strike, 30.0),
            ("</>", BubbleAction::Code, 38.0),
            ("待办", BubbleAction::Todo, 44.0),
            ("清除", BubbleAction::Clear, 44.0),
        ];
        let mut bx = x + 6.0;
        let mut buttons = Vec::with_capacity(items.len() + 6);
        for (label, action, w) in items {
            buttons.push(BubbleButton {
                rect: Rect::new(bx, y + 4.0, w, 24.0),
                label,
                action,
                swatch_kind: None,
            });
            bx += w + 2.0;
        }
        // 第 2 行：思源高亮底色与文字颜色快捷点
        let color_defs: [(&str, BubbleAction, Option<(&str, bool)>); 6] = [
            ("黄", BubbleAction::BgColor(Some("light-yellow")), Some(("light-yellow", true))),
            ("绿", BubbleAction::BgColor(Some("light-green")), Some(("light-green", true))),
            ("蓝", BubbleAction::BgColor(Some("light-blue")), Some(("light-blue", true))),
            ("红字", BubbleAction::TextColor(Some("red")), Some(("red", false))),
            ("紫字", BubbleAction::TextColor(Some("purple")), Some(("purple", false))),
            ("×", BubbleAction::BgColor(None), None),
        ];
        let cw = (bubble_w - 12.0 - 5.0 * 4.0) / 6.0;
        for (i, (label, action, sk)) in color_defs.into_iter().enumerate() {
            buttons.push(BubbleButton {
                rect: Rect::new(x + 6.0 + i as f32 * (cw + 4.0), y + 32.0, cw, 24.0),
                label,
                action,
                swatch_kind: sk,
            });
        }
        Some(BubbleGeom { card, buttons })
    }
}

fn paint_slash_overlay(
    frame: &mut Frame<'_>,
    clip: Rect,
    ox: f32,
    oy: f32,
    theme: &Theme,
    dark: bool,
    slash: &SlashOverlayGeom,
    selected_idx: usize,
) {
    let card = Rect::new(ox + slash.card.x, oy + slash.card.y, slash.card.w, slash.card.h);
    paint_float_card(frame, card, 8.0, theme, dark);

    // Header
    let hdr_font = Font::ui(11.5).weight(FontWeight::SEMIBOLD);
    let hint_font = Font::mono(10.5);
    let hdr_text = if slash.query.is_empty() {
        "/ 或 、 插入块或命令".to_string()
    } else {
        format!("/{}", slash.query)
    };
    let hdr_base = card.y + SLASH_PAD + 15.0;
    frame.text_line(
        hdr_font,
        (card.x + SLASH_PAD + 6.0, hdr_base),
        &hdr_text,
        TextDirection::Ltr,
        theme.accent,
        clip,
    );
    let hint = if slash.total_count > slash.vis_rows {
        let start = slash.scroll_top + 1;
        let end = (slash.scroll_top + slash.vis_rows).min(slash.total_count);
        format!("{start}-{end}/{} · 滚轮/↑↓", slash.total_count)
    } else {
        "↑↓ 回车".to_string()
    };
    let hw = frame.measure_line(hint_font, &hint, TextDirection::Ltr);
    frame.text_line(
        hint_font,
        (card.x + card.w - SLASH_PAD - 6.0 - hw, hdr_base),
        &hint,
        TextDirection::Ltr,
        theme.muted_foreground.alpha(0.8),
        clip,
    );
    frame.rect(
        Rect::new(
            card.x + SLASH_PAD,
            card.y + SLASH_PAD + SLASH_HEADER_H - 4.0,
            card.w - SLASH_PAD * 2.0,
            1.0,
        ),
        theme.border.alpha(0.7),
    );

    if slash.empty {
        let ef = Font::ui(12.5);
        let msg = "无匹配命令";
        let mw = frame.measure_line(ef, msg, TextDirection::Ltr);
        frame.text_line(
            ef,
            (card.x + (card.w - mw) * 0.5, card.y + SLASH_PAD + SLASH_HEADER_H + 19.0),
            msg,
            TextDirection::Ltr,
            theme.muted_foreground,
            clip,
        );
        return;
    }

    let badge_font = Font::mono(10.5).weight(FontWeight::SEMIBOLD);
    let label_font = Font::ui(12.5).weight(FontWeight::MEDIUM);
    let key_font = Font::mono(10.5);

    for item in &slash.items {
        let r = Rect::new(ox + item.rect.x, oy + item.rect.y, item.rect.w, item.rect.h);
        let is_sel = item.abs_idx == selected_idx;
        if is_sel {
            frame.rounded(
                r,
                5.0,
                theme.accent.alpha(if dark { 0.24 } else { 0.13 }),
            );
        }

        let badge = Rect::new(r.x + 5.0, r.y + (r.h - 20.0) * 0.5, 24.0, 20.0);
        frame.rounded(
            badge,
            4.0,
            if is_sel {
                theme.accent.alpha(if dark { 0.35 } else { 0.18 })
            } else {
                theme.muted.alpha(if dark { 0.9 } else { 0.85 })
            },
        );
        let icon = slash_cmd_icon(item.cmd);
        let iw = frame.measure_line(badge_font, icon, TextDirection::Ltr);
        frame.text_line(
            badge_font,
            (badge.x + (badge.w - iw) * 0.5, badge.y + 14.0),
            icon,
            TextDirection::Ltr,
            if is_sel {
                theme.accent
            } else {
                theme.foreground.alpha(0.85)
            },
            clip,
        );

        let text_base = r.y + r.h * 0.5 + 4.5;
        frame.text_line(
            label_font,
            (badge.x + badge.w + 8.0, text_base),
            item.label,
            TextDirection::Ltr,
            if is_sel {
                theme.foreground
            } else {
                theme.foreground.alpha(0.92)
            },
            clip,
        );

        if !item.shortcut.is_empty() {
            let sw = frame.measure_line(key_font, item.shortcut, TextDirection::Ltr);
            frame.text_line(
                key_font,
                (r.x + r.w - 6.0 - sw, text_base - 0.5),
                item.shortcut,
                TextDirection::Ltr,
                theme.muted_foreground.alpha(0.85),
                clip,
            );
        } else if !item.category.is_empty() {
            let cw = frame.measure_line(key_font, item.category, TextDirection::Ltr);
            frame.text_line(
                key_font,
                (r.x + r.w - 6.0 - cw, text_base - 0.5),
                item.category,
                TextDirection::Ltr,
                theme.muted_foreground.alpha(0.55),
                clip,
            );
        }
    }

    // 可拖动/可点击滚动条
    if let Some(track) = slash.scrollbar_track {
        let tx = ox + track.x;
        let ty = oy + track.y;
        let th = track.h;
        frame.rounded(
            Rect::new(tx + 2.0, ty, 4.0, th),
            2.0,
            theme.muted_foreground.alpha(0.14),
        );
        let thumb_h = (th * slash.vis_rows as f32 / slash.total_count as f32).max(20.0);
        let max_scroll = slash.total_count.saturating_sub(slash.vis_rows).max(1) as f32;
        let thumb_y = ty + (th - thumb_h) * (slash.scroll_top as f32 / max_scroll);
        frame.rounded(
            Rect::new(tx + 2.0, thumb_y, 4.0, thumb_h),
            2.0,
            theme.muted_foreground.alpha(if dark { 0.55 } else { 0.45 }),
        );
    }
}

fn paint_wikilink_overlay(
    frame: &mut Frame<'_>,
    clip: Rect,
    ox: f32,
    oy: f32,
    theme: &Theme,
    dark: bool,
    wl: &WikiLinkOverlayGeom,
    selected_idx: usize,
) {
    let card = Rect::new(ox + wl.card.x, oy + wl.card.y, wl.card.w, wl.card.h);
    paint_float_card(frame, card, 8.0, theme, dark);

    let hdr_font = Font::ui(11.5).weight(FontWeight::SEMIBOLD);
    let hdr_text = if wl.query.is_empty() {
        "[[ 或 【【 链接到笔记".to_string()
    } else {
        format!("[[{}]]", wl.query)
    };
    frame.text_line(
        hdr_font,
        (card.x + SLASH_PAD + 6.0, card.y + SLASH_PAD + 15.0),
        &hdr_text,
        TextDirection::Ltr,
        theme.accent,
        clip,
    );
    frame.rect(
        Rect::new(card.x + 8.0, card.y + SLASH_PAD + SLASH_HEADER_H - 3.0, card.w - 16.0, 1.0),
        theme.border.alpha(0.75),
    );

    let row_font = Font::ui(12.5).weight(FontWeight::MEDIUM);
    for it in &wl.items {
        let r = Rect::new(ox + it.rect.x, oy + it.rect.y, it.rect.w, it.rect.h);
        let active = it.abs_idx == selected_idx;
        if active {
            frame.rounded(r, 5.0, theme.accent.alpha(if dark { 0.28 } else { 0.14 }));
        }
        let fg = if it.is_create || active {
            theme.accent
        } else {
            theme.foreground
        };
        let label = if it.label.chars().count() > 24 {
            format!("{}…", it.label.chars().take(23).collect::<String>())
        } else {
            it.label.clone()
        };
        frame.text_line(
            row_font,
            (r.x + 8.0, r.y + r.h * 0.5 + 4.5),
            &label,
            TextDirection::Ltr,
            fg,
            clip,
        );
    }
    let _ = wl.total_count;
    let _ = wl.scroll_top;
}

#[allow(clippy::too_many_arguments)]
fn paint_lang_picker_overlay(
    frame: &mut Frame<'_>,
    clip: Rect,
    ox: f32,
    oy: f32,
    theme: &Theme,
    dark: bool,
    lp: &LangPickerOverlayGeom,
    selected_idx: usize,
    hovered_idx: Option<usize>,
) {
    let card = Rect::new(ox + lp.card.x, oy + lp.card.y, lp.card.w, lp.card.h);
    paint_float_card(frame, card, 8.0, theme, dark);

    // 顶部搜索输入显示框
    let sr = Rect::new(
        ox + lp.search_rect.x,
        oy + lp.search_rect.y,
        lp.search_rect.w,
        lp.search_rect.h,
    );
    frame.rounded(
        sr,
        5.0,
        if dark {
            Color::hex(0x0F131B)
        } else {
            theme.muted
        },
    );
    frame.stroke_rounded(
        sr,
        5.0,
        StrokeStyle::new(1.0),
        theme.accent.alpha(0.55),
        clip,
    );
    let sfont = Font::ui(12.0);
    let sm = frame.metrics(sfont);
    let sbase = sr.y + (sr.h - sm.ascent - sm.descent) * 0.5 + sm.ascent;
    let (stext, sfg) = if lp.query.is_empty() {
        ("搜索语言（如 rust / sql / none）", theme.muted_foreground)
    } else {
        (lp.query.as_str(), theme.foreground)
    };
    frame.text_line(sfont, (sr.x + 8.0, sbase), stext, TextDirection::Ltr, sfg, clip);
    if !lp.query.is_empty() {
        let tw = frame.measure_line(sfont, &lp.query, TextDirection::Ltr);
        frame.rect(
            Rect::new(sr.x + 9.0 + tw, sr.y + 4.0, 1.5, (sr.h - 8.0).max(10.0)),
            theme.accent,
        );
    }

    frame.rect(
        Rect::new(
            card.x + 8.0,
            card.y + LANG_PICKER_PAD + LANG_PICKER_SEARCH_H + 1.0,
            card.w - 16.0,
            1.0,
        ),
        theme.border.alpha(0.75),
    );

    let row_font = Font::ui(12.0).weight(FontWeight::MEDIUM);
    let hint_font = Font::mono(10.0);
    let rm = frame.metrics(row_font);
    let hm = frame.metrics(hint_font);
    for it in &lp.items {
        let r = Rect::new(ox + it.rect.x, oy + it.rect.y, it.rect.w, it.rect.h);
        let active = it.abs_idx == selected_idx || hovered_idx == Some(it.abs_idx);
        if active {
            frame.rounded(r, 5.0, theme.accent.alpha(if dark { 0.28 } else { 0.14 }));
        } else if it.is_current {
            frame.rounded(r, 5.0, theme.muted.alpha(if dark { 0.55 } else { 0.70 }));
        }
        let mark = if it.is_current { "✓ " } else { "  " };
        let label = format!("{mark}{}", it.label);
        let max_chars = 18usize;
        let shown = if label.chars().count() > max_chars {
            format!("{}…", label.chars().take(max_chars - 1).collect::<String>())
        } else {
            label
        };
        let rbase = r.y + (r.h - rm.ascent - rm.descent) * 0.5 + rm.ascent;
        let fg = if it.is_current || active {
            theme.accent
        } else {
            theme.foreground
        };
        frame.text_line(row_font, (r.x + 5.0, rbase), &shown, TextDirection::Ltr, fg, clip);

        let hw = frame.measure_line(hint_font, &it.hint, TextDirection::Ltr);
        let hbase = r.y + (r.h - hm.ascent - hm.descent) * 0.5 + hm.ascent;
        frame.text_line(
            hint_font,
            (r.right() - hw - 6.0, hbase),
            &it.hint,
            TextDirection::Ltr,
            if active {
                theme.accent.alpha(0.85)
            } else {
                theme.muted_foreground
            },
            clip,
        );
    }

    if let Some(track) = lp.scrollbar_track {
        let tx = ox + track.x;
        let ty = oy + track.y;
        let th = track.h;
        frame.rounded(
            Rect::new(tx + 2.0, ty, 4.0, th),
            2.0,
            theme.muted_foreground.alpha(0.14),
        );
        let thumb_h = (th * lp.vis_rows as f32 / lp.total_count.max(1) as f32).max(20.0);
        let max_scroll = lp.total_count.saturating_sub(lp.vis_rows).max(1) as f32;
        let thumb_y = ty + (th - thumb_h) * (lp.scroll_top as f32 / max_scroll);
        frame.rounded(
            Rect::new(tx + 2.0, thumb_y, 4.0, thumb_h),
            2.0,
            theme.muted_foreground.alpha(if dark { 0.55 } else { 0.45 }),
        );
    }
}

fn paint_block_menu_overlay(
    frame: &mut Frame<'_>,
    clip: Rect,
    ox: f32,
    oy: f32,
    theme: &Theme,
    dark: bool,
    menu: &BlockMenuGeom,
    hovered_idx: Option<usize>,
) {
    let card = Rect::new(ox + menu.card.x, oy + menu.card.y, menu.card.w, menu.card.h);
    paint_float_card(frame, card, 8.0, theme, dark);

    for dy in &menu.dividers_y {
        frame.rect(
            Rect::new(card.x + 8.0, oy + dy, card.w - 16.0, 1.0),
            theme.border.alpha(0.75),
        );
    }

    let grid_font = Font::ui(12.0).weight(FontWeight::MEDIUM);
    let row_font = Font::ui(12.5).weight(FontWeight::MEDIUM);

    for (idx, btn) in menu.buttons.iter().enumerate() {
        let r = Rect::new(ox + btn.rect.x, oy + btn.rect.y, btn.rect.w, btn.rect.h);
        let is_hover = hovered_idx == Some(idx);
        if btn.is_grid {
            let bg = if let Some(sw) = btn.swatch_bg
                && let Some(c) = map_block_bg(sw, dark)
            {
                c
            } else if is_hover {
                theme.accent.alpha(if dark { 0.28 } else { 0.14 })
            } else {
                theme.muted.alpha(if dark { 0.75 } else { 0.85 })
            };
            frame.rounded(r, 5.0, bg);
            if btn.swatch_bg.is_some() {
                frame.stroke_rounded(
                    r,
                    5.0,
                    StrokeStyle::new(if is_hover { 1.5 } else { 1.0 }),
                    if is_hover { theme.accent } else { theme.border },
                    clip,
                );
            }
            let lw = frame.measure_line(grid_font, btn.label, TextDirection::Ltr);
            frame.text_line(
                grid_font,
                (r.x + (r.w - lw) * 0.5, r.y + r.h * 0.5 + 4.0),
                btn.label,
                TextDirection::Ltr,
                if is_hover {
                    theme.accent
                } else {
                    theme.foreground
                },
                clip,
            );
        } else {
            if is_hover {
                frame.rounded(
                    r,
                    5.0,
                    if btn.is_danger {
                        theme.danger.alpha(if dark { 0.24 } else { 0.12 })
                    } else {
                        theme.accent.alpha(if dark { 0.22 } else { 0.12 })
                    },
                );
            }
            let fg = if btn.is_danger {
                theme.danger
            } else {
                theme.foreground
            };
            frame.text_line(
                row_font,
                (r.x + 8.0, r.y + r.h * 0.5 + 4.5),
                btn.label,
                TextDirection::Ltr,
                fg,
                clip,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_selection_bubble(
    frame: &mut Frame<'_>,
    clip: Rect,
    ox: f32,
    oy: f32,
    theme: &Theme,
    dark: bool,
    bubble: &BubbleGeom,
    marks: &Marks,
    is_todo: bool,
    hovered_idx: Option<usize>,
) {
    let card = Rect::new(ox + bubble.card.x, oy + bubble.card.y, bubble.card.w, bubble.card.h);
    paint_float_card(frame, card, 7.0, theme, dark);

    let font = Font::ui(12.0).weight(FontWeight::SEMIBOLD);
    for (idx, btn) in bubble.buttons.iter().enumerate() {
        let r = Rect::new(ox + btn.rect.x, oy + btn.rect.y, btn.rect.w, btn.rect.h);
        let active = match btn.action {
            BubbleAction::Bold => marks.bold,
            BubbleAction::Italic => marks.italic,
            BubbleAction::Underline => marks.underline,
            BubbleAction::Strike => marks.strike,
            BubbleAction::Code => marks.code,
            BubbleAction::Todo => is_todo,
            BubbleAction::Clear | BubbleAction::BgColor(_) | BubbleAction::TextColor(_) => false,
        };
        let is_hover = hovered_idx == Some(idx);
        if let Some((pname, is_bg)) = btn.swatch_kind {
            if is_bg && let Some(c) = map_inline_bg(pname, dark) {
                frame.rounded(r, 5.0, c);
            } else if is_hover {
                frame.rounded(r, 5.0, theme.muted);
            }
            if is_hover {
                frame.stroke_rounded(r, 5.0, StrokeStyle::new(1.0), theme.accent, clip);
            }
        } else if active || is_hover {
            frame.rounded(
                r,
                5.0,
                if active {
                    theme.accent
                } else {
                    theme.muted
                },
            );
        }
        let fg = if active {
            Color::hex(0xFFFFFF)
        } else if let Some((pname, false)) = btn.swatch_kind
            && let Some(c) = map_text_color(pname, dark)
        {
            c
        } else {
            theme.foreground
        };
        let lw = frame.measure_line(font, btn.label, TextDirection::Ltr);
        frame.text_line(
            font,
            (r.x + (r.w - lw) * 0.5, r.y + r.h * 0.5 + 4.0),
            btn.label,
            TextDirection::Ltr,
            fg,
            clip,
        );
    }
}

// ── 布局构建引擎 ──────────────────────────────────────────────────────────

struct InlineLayoutCtx<'a> {
    math_cache: &'a mut HashMap<u64, Result<RasterizedMathBitmap, String>>,
    image_cache: &'a mut ImageCache,
    active_note_images: &'a mut HashSet<String>,
    pending_image_requests: &'a mut Vec<String>,
    sync_image_load: bool,
    allow_remote_images: bool,
    dark: bool,
    dpr: f32,
    block_id: BlockId,
    editing_eq_preview: Option<&'a (Pos, String)>,
    editing_caret: Option<Pos>,
    max_inline_img_h: f32,
}

fn math_cache_key(
    src: &str,
    display: bool,
    font_size_px: f32,
    fg_rgb: [u8; 3],
    max_w: f32,
    dpr: f32,
) -> u64 {
    let mut h = DefaultHasher::new();
    src.hash(&mut h);
    display.hash(&mut h);
    (font_size_px.round() as i32).hash(&mut h);
    fg_rgb.hash(&mut h);
    (max_w.round() as i32).hash(&mut h);
    ((dpr * 10.0).round() as u16).hash(&mut h);
    h.finish()
}

fn get_or_render_math<'a>(
    cache: &'a mut HashMap<u64, Result<RasterizedMathBitmap, String>>,
    src: &str,
    display: bool,
    font_size_px: f32,
    fg_rgb: [u8; 3],
    max_w: f32,
    dpr: f32,
) -> (u64, &'a Result<RasterizedMathBitmap, String>) {
    let key = math_cache_key(src, display, font_size_px, fg_rgb, max_w, dpr);
    if !cache.contains_key(&key) {
        if cache.len() >= MAX_MATH_CACHE {
            cache.clear();
        }
        let res = rasterize_math_to_rgba(src, display, font_size_px, fg_rgb, max_w, dpr);
        cache.insert(key, res);
    }
    (key, cache.get(&key).expect("math cache entry"))
}

fn diagram_cache_key(kind: DiagramKind, source: &str, dark: bool, max_w: f32, dpr: f32) -> u64 {
    let mut h = DefaultHasher::new();
    kind.hash(&mut h);
    source.hash(&mut h);
    dark.hash(&mut h);
    (max_w.round() as i32).hash(&mut h);
    ((dpr * 10.0).round() as u16).hash(&mut h);
    h.finish()
}

fn highlight_cache_key(code: &str, lang: &str, dark: bool) -> u64 {
    let mut h = DefaultHasher::new();
    code.hash(&mut h);
    lang.hash(&mut h);
    dark.hash(&mut h);
    h.finish()
}

struct LayoutCtx<'a> {
    session: &'a RichEditorSession,
    image_cache: &'a mut ImageCache,
    active_note_images: &'a mut HashSet<String>,
    db_active_view: &'a HashMap<BlockId, usize>,
    db_parse_cache: &'a mut HashMap<BlockId, (u64, database::Base)>,
    highlight_cache: &'a mut HashMap<(BlockId, u64), Vec<CodeHighlightSpan>>,
    math_cache: &'a mut HashMap<u64, Result<RasterizedMathBitmap, String>>,
    diagram_cache: &'a mut HashMap<u64, DiagramCacheEntry>,
    diagram_cache_bytes: &'a mut usize,
    diagram_last_ready: &'a mut HashMap<BlockId, (Arc<RasterizedBitmap>, bool)>,
    diagram_debounce: &'a mut HashMap<BlockId, (u64, Instant)>,
    active_diagram_keys: &'a mut HashSet<u64>,
    diagram_force_source: &'a HashSet<BlockId>,
    pending_diagram_requests: &'a mut Vec<DiagramRenderRequest>,
    pending_image_requests: &'a mut Vec<String>,
    editing_eq_preview: Option<&'a (Pos, String)>,
    editing_caret: Option<Pos>,
    dark: bool,
    dpr: f32,
    read_only: bool,
    sync_diagram_render: bool,
    allow_remote_images: bool,
    blocks: Vec<BlockHit>,
    columns: Vec<ColumnHit>,
    lines: Vec<VisualLine>,
    decors: Vec<DrawDecor>,
    cells: Vec<CellHit>,
    images: Vec<ImageHit>,
    wikilinks: Vec<WikiLinkHit>,
    links: Vec<LinkHit>,
    equations: Vec<EquationHit>,
    tocs: Vec<TocHit>,
    db_hits: Vec<DbWidgetHit>,
    code_actions: Vec<CodeActionHit>,
}

#[allow(clippy::too_many_arguments)]
fn build_layout(
    frame: &mut Frame<'_>,
    canvas_w: f32,
    dark: bool,
    dpr: f32,
    read_only: bool,
    sync_diagram_render: bool,
    allow_remote_images: bool,
    session: &RichEditorSession,
    image_cache: &mut ImageCache,
    active_note_images: &mut HashSet<String>,
    db_active_view: &HashMap<BlockId, usize>,
    db_parse_cache: &mut HashMap<BlockId, (u64, database::Base)>,
    highlight_cache: &mut HashMap<(BlockId, u64), Vec<CodeHighlightSpan>>,
    math_cache: &mut HashMap<u64, Result<RasterizedMathBitmap, String>>,
    diagram_cache: &mut HashMap<u64, DiagramCacheEntry>,
    diagram_cache_bytes: &mut usize,
    diagram_last_ready: &mut HashMap<BlockId, (Arc<RasterizedBitmap>, bool)>,
    diagram_debounce: &mut HashMap<BlockId, (u64, Instant)>,
    active_diagram_keys: &mut HashSet<u64>,
    diagram_force_source: &HashSet<BlockId>,
    pending_diagram_requests: &mut Vec<DiagramRenderRequest>,
    pending_image_requests: &mut Vec<String>,
    editing_eq_preview: Option<&(Pos, String)>,
    editing_caret: Option<Pos>,
) -> VisualLayout {
    let width = canvas_w.max(120.0);
    let content_x = GUTTER_W + 10.0;
    let content_w = (width - content_x - PAD_RIGHT).max(80.0);

    let mut ctx = LayoutCtx {
        session,
        image_cache,
        active_note_images,
        db_active_view,
        db_parse_cache,
        highlight_cache,
        math_cache,
        diagram_cache,
        diagram_cache_bytes,
        diagram_last_ready,
        diagram_debounce,
        active_diagram_keys,
        diagram_force_source,
        pending_diagram_requests,
        pending_image_requests,
        editing_eq_preview,
        editing_caret,
        dark,
        dpr,
        read_only,
        sync_diagram_render,
        allow_remote_images,
        blocks: Vec::new(),
        columns: Vec::new(),
        lines: Vec::new(),
        decors: Vec::new(),
        cells: Vec::new(),
        images: Vec::new(),
        wikilinks: Vec::new(),
        links: Vec::new(),
        equations: Vec::new(),
        tocs: Vec::new(),
        db_hits: Vec::new(),
        code_actions: Vec::new(),
    };

    let doc_blocks = &session.doc().blocks;
    let mut y = PAD_TOP;
    let mut idx = 0usize;
    while idx < doc_blocks.len() {
        let blk = &doc_blocks[idx];
        y = ctx.layout_block(frame, doc_blocks, idx, blk, content_x, content_w, y, 0, false);
        // 标题折叠：跳过后续直到同级或更高级标题
        if let BlockKind::Heading { level, .. } = blk.kind
            && blk.folded
        {
            let mut hidden = 0usize;
            let mut j = idx + 1;
            while j < doc_blocks.len() {
                if let BlockKind::Heading { level: nl, .. } = doc_blocks[j].kind
                    && nl <= level
                {
                    break;
                }
                hidden += 1;
                j += 1;
            }
            if hidden > 0 {
                let badge_w = 88.0;
                let badge_r = Rect::new(content_x, y, badge_w, 20.0);
                ctx.decors.push(DrawDecor::FoldBadge {
                    block_id: blk.id,
                    rect: badge_r,
                    label: format!("… 已折叠 {hidden} 块"),
                });
                y += 24.0;
                idx = j;
                y += BLOCK_GAP;
                continue;
            }
        }
        y += BLOCK_GAP;
        idx += 1;
    }

    // 扫描所有非代码视觉行中的 `[[target]]` / `[[target|alias]]` 以支持高亮与点击跳转
    for line in &ctx.lines {
        if session
            .core()
            .is_code(line.block_id)
        {
            continue;
        }
        let mut combined = String::new();
        let mut seg_start_byte = None;
        for seg in &line.segments {
            if seg_start_byte.is_none() {
                seg_start_byte = Some(seg.byte_start);
            }
            combined.push_str(&seg.text);
        }
        let Some(base_b) = seg_start_byte else {
            continue;
        };
        let mut cursor = 0usize;
        while let Some(rel_open) = combined[cursor..].find("[[") {
            let open_i = cursor + rel_open;
            let after = &combined[open_i + 2..];
            let Some(rel_close) = after.find("]]") else {
                break;
            };
            let close_i = open_i + 2 + rel_close + 2;
            let inner = &after[..rel_close];
            let target = inner.split('|').next().unwrap_or(inner).trim();
            if !target.is_empty() && !target.contains('\n') {
                let x0 = line.x_for_offset(base_b + open_i);
                let x1 = line.x_for_offset(base_b + close_i);
                if x1 > x0 + 2.0 {
                    ctx.wikilinks.push(WikiLinkHit {
                        rect: Rect::new(x0, line.y + 1.0, x1 - x0, line.h - 2.0),
                        target: target.to_string(),
                    });
                }
            }
            cursor = close_i;
        }
    }

    // 扫描所有视觉行中的行内公式片段与链接/附件命中区
    for line in &ctx.lines {
        for seg in &line.segments {
            if let Some(src) = seg.marks.inline.as_ref().and_then(Inline::equation) {
                ctx.equations.push(EquationHit {
                    rect: Rect::new(seg.x - 3.0, line.y + 1.0, seg.w + 6.0, line.h - 2.0),
                    pos: Pos::new(line.block_id, seg.byte_start),
                    source: src.to_string(),
                });
            }
            if let Some(url) = seg.marks.link.as_deref()
                && !url.is_empty()
                && seg.w > 2.0
            {
                let hit_rect = Rect::new(seg.x, line.y + 1.0, seg.w, line.h - 2.0);
                if let Some(raw) = url.strip_prefix("quiet-wiki:") {
                    let target = raw
                        .split('|')
                        .next()
                        .unwrap_or(raw)
                        .split('#')
                        .next()
                        .unwrap_or(raw)
                        .trim();
                    if !target.is_empty() {
                        ctx.wikilinks.push(WikiLinkHit {
                            rect: hit_rect,
                            target: target.to_string(),
                        });
                    }
                } else {
                    ctx.links.push(LinkHit {
                        rect: hit_rect,
                        url: url.to_string(),
                    });
                }
            }
        }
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
        total_height: (y + PAD_BOTTOM).max(MIN_CANVAS_H),
        blocks: ctx.blocks,
        columns: ctx.columns,
        lines: ctx.lines,
        decors: ctx.decors,
        cells: ctx.cells,
        images: ctx.images,
        wikilinks: ctx.wikilinks,
        links: ctx.links,
        equations: ctx.equations,
        tocs: ctx.tocs,
        db_hits: ctx.db_hits,
        code_actions: ctx.code_actions,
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
        let gutter_x = if x > GUTTER_W + 24.0 {
            (x - 16.0).max(4.0)
        } else {
            4.0
        };
        let gutter_rect = Rect::new(gutter_x, y, 18.0, 22.0);
        let mut fallback_offset = 0;
        let bg_tint_slot = blk.bg.as_ref().map(|c| {
            let slot = self.decors.len();
            self.decors.push(DrawDecor::BlockBgTint {
                rect: Rect::default(),
                color_name: c.0.clone(),
            });
            (slot, c.0.clone())
        });
        let bg_start_y = y;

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
                let h_gutter = Rect::new(4.0, y + (line_h - 22.0) * 0.5, 18.0, 22.0);
                let h_fold = Rect::new(23.0, y + (line_h - 22.0) * 0.5, 14.0, 22.0);
                let mut lines = {
                    let mut ictx = InlineLayoutCtx {
                        math_cache: self.math_cache,
                        image_cache: self.image_cache,
                        active_note_images: self.active_note_images,
                        pending_image_requests: self.pending_image_requests,
                        sync_image_load: self.sync_diagram_render,
                        allow_remote_images: self.allow_remote_images,
                        dark: self.dark,
                        dpr: self.dpr,
                        block_id: blk.id,
                        editing_eq_preview: self.editing_eq_preview,
                        editing_caret: self.editing_caret,
                        max_inline_img_h: MAX_INLINE_IMG_HEIGHT,
                    };
                    wrap_rich_text(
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
                        Some(&mut ictx),
                    )
                };
                apply_lines_align(&mut lines, x, avail_w, blk.align);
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
                    x,
                    w: avail_w,
                    y: start_y,
                    h: (y - start_y).max(line_h),
                    gutter_rect: h_gutter,
                    fold_rect: Some(h_fold),
                    is_folded: blk.folded,
                    is_empty_para: false,
                    plain_text,
                    anchor_id,
                    checkbox_rect: None,
                    timer_rect: None,
                    fallback_offset: 0,
                });
            }
            BlockKind::Text => {
                let display_eq = if blk.align == Align::Center
                    && blk.text.text == "\u{fffc}"
                    && blk.text.runs.len() == 1
                {
                    blk.text.runs[0]
                        .marks
                        .inline
                        .as_ref()
                        .and_then(Inline::equation)
                } else {
                    None
                };
                if let Some(orig_src) = display_eq {
                    let eq_pos = Pos::new(blk.id, 0);
                    let active_src = self
                        .editing_eq_preview
                        .filter(|(p, _)| *p == eq_pos)
                        .map_or(orig_src, |(_, s)| s.as_str());
                    let fg_rgb = if self.dark {
                        [232, 237, 245]
                    } else {
                        [24, 24, 27]
                    };
                    let max_eq_w = (avail_w - 32.0).max(80.0);
                    let (ck, res) = get_or_render_math(
                        self.math_cache,
                        active_src,
                        true,
                        18.0,
                        fg_rgb,
                        max_eq_w,
                        self.dpr,
                    );
                    let (card_h, cache_key, bitmap_size, err_msg) = match res {
                        Ok(mb) => {
                            let h = (mb.bitmap.logical_h + 48.0).clamp(72.0, 440.0);
                            (
                                h,
                                Some(ck),
                                Some((mb.bitmap.logical_w, mb.bitmap.logical_h)),
                                None,
                            )
                        }
                        Err(e) => (82.0, None, None, Some(e.clone())),
                    };
                    let card_r = Rect::new(x, y, avail_w, card_h);
                    self.decors.push(DrawDecor::DisplayEquationCard {
                        rect: card_r,
                        rendered: render_latex_unicode(active_src),
                        raw: active_src.to_string(),
                        cache_key,
                        bitmap_size,
                        err_msg,
                    });
                    self.equations.push(EquationHit {
                        rect: card_r,
                        pos: eq_pos,
                        source: orig_src.to_string(),
                    });
                    y += card_h;
                    fallback_offset = blk.text.len();
                } else if let Some((span_tok, _desc)) = self.session.time_directive_of(blk.id) {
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
                    let mut lines = {
                        let mut ictx = InlineLayoutCtx {
                            math_cache: self.math_cache,
                            image_cache: self.image_cache,
                            active_note_images: self.active_note_images,
                            pending_image_requests: self.pending_image_requests,
                            sync_image_load: self.sync_diagram_render,
                            allow_remote_images: self.allow_remote_images,
                            dark: self.dark,
                            dpr: self.dpr,
                            block_id: blk.id,
                            editing_eq_preview: self.editing_eq_preview,
                            editing_caret: self.editing_caret,
                            max_inline_img_h: MAX_INLINE_IMG_HEIGHT,
                        };
                        wrap_rich_text(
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
                            Some(&mut ictx),
                        )
                    };
                    apply_lines_align(&mut lines, x, avail_w, blk.align);
                    y = lines.last().map_or(y + line_h, |l| l.y + l.h);
                    self.lines.extend(lines);
                }
                self.blocks.push(BlockHit {
                    block_id: blk.id,
                    x,
                    w: avail_w,
                    y: start_y,
                    h: (y - start_y).max(22.0),
                    gutter_rect,
                    fold_rect: (!blk.children.is_empty()).then(|| Rect::new(23.0, start_y, 14.0, 22.0)),
                    is_folded: blk.folded,
                    is_empty_para: blk.text.is_empty() && blk.children.is_empty(),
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
                    let mut lines = {
                        let mut ictx = InlineLayoutCtx {
                            math_cache: self.math_cache,
                            image_cache: self.image_cache,
                            active_note_images: self.active_note_images,
                            pending_image_requests: self.pending_image_requests,
                            sync_image_load: self.sync_diagram_render,
                            allow_remote_images: self.allow_remote_images,
                            dark: self.dark,
                            dpr: self.dpr,
                            block_id: blk.id,
                            editing_eq_preview: self.editing_eq_preview,
                            editing_caret: self.editing_caret,
                            max_inline_img_h: MAX_INLINE_IMG_HEIGHT,
                        };
                        wrap_rich_text(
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
                            Some(&mut ictx),
                        )
                    };
                    apply_lines_align(&mut lines, x + marker_w, (avail_w - marker_w).max(60.0), blk.align);
                    y = lines.last().map_or(y + line_h, |l| l.y + l.h);
                    self.lines.extend(lines);
                }
                self.blocks.push(BlockHit {
                    block_id: blk.id,
                    x,
                    w: avail_w,
                    y: start_y,
                    h: (y - start_y).max(line_h),
                    gutter_rect,
                    fold_rect: (!blk.children.is_empty()).then(|| Rect::new(23.0, start_y, 14.0, 22.0)),
                    is_folded: blk.folded,
                    is_empty_para: false,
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
                let mut lines = {
                    let mut ictx = InlineLayoutCtx {
                        math_cache: self.math_cache,
                        image_cache: self.image_cache,
                        active_note_images: self.active_note_images,
                        pending_image_requests: self.pending_image_requests,
                        sync_image_load: self.sync_diagram_render,
                        allow_remote_images: self.allow_remote_images,
                        dark: self.dark,
                        dpr: self.dpr,
                        block_id: blk.id,
                        editing_eq_preview: self.editing_eq_preview,
                        editing_caret: self.editing_caret,
                        max_inline_img_h: MAX_INLINE_IMG_HEIGHT,
                    };
                    wrap_rich_text(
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
                        Some(&mut ictx),
                    )
                };
                apply_lines_align(&mut lines, x + marker_w, (avail_w - marker_w).max(60.0), blk.align);
                y = lines.last().map_or(y + line_h, |l| l.y + l.h);
                self.lines.extend(lines);
                self.blocks.push(BlockHit {
                    block_id: blk.id,
                    x,
                    w: avail_w,
                    y: start_y,
                    h: (y - start_y).max(line_h),
                    gutter_rect,
                    fold_rect: (!blk.children.is_empty()).then(|| Rect::new(23.0, start_y, 14.0, 22.0)),
                    is_folded: blk.folded,
                    is_empty_para: false,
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
                let mut lines = {
                    let mut ictx = InlineLayoutCtx {
                        math_cache: self.math_cache,
                        image_cache: self.image_cache,
                        active_note_images: self.active_note_images,
                        pending_image_requests: self.pending_image_requests,
                        sync_image_load: self.sync_diagram_render,
                        allow_remote_images: self.allow_remote_images,
                        dark: self.dark,
                        dpr: self.dpr,
                        block_id: blk.id,
                        editing_eq_preview: self.editing_eq_preview,
                        editing_caret: self.editing_caret,
                        max_inline_img_h: MAX_INLINE_IMG_HEIGHT,
                    };
                    wrap_rich_text(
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
                        Some(&mut ictx),
                    )
                };
                apply_lines_align(&mut lines, text_x, text_w, blk.align);
                y = lines.last().map_or(y + line_h, |l| l.y + l.h);
                self.lines.extend(lines);
                self.blocks.push(BlockHit {
                    block_id: blk.id,
                    x,
                    w: avail_w,
                    y: start_y,
                    h: (y - start_y).max(line_h),
                    gutter_rect,
                    fold_rect: (!blk.children.is_empty()).then(|| Rect::new(23.0, start_y, 14.0, 22.0)),
                    is_folded: blk.folded,
                    is_empty_para: false,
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
                    x,
                    w: avail_w,
                    y: start_y,
                    h: 36.0,
                    gutter_rect,
                    fold_rect: (!blk.children.is_empty()).then(|| Rect::new(23.0, start_y, 14.0, 22.0)),
                    is_folded: blk.folded,
                    is_empty_para: false,
                    plain_text,
                    anchor_id,
                    checkbox_rect: None,
                    timer_rect: None,
                    fallback_offset: 0,
                });
                y += pad_y;
                if !blk.text.is_empty() || blk.children.is_empty() {
                    let mut lines = {
                        let mut ictx = InlineLayoutCtx {
                            math_cache: self.math_cache,
                            image_cache: self.image_cache,
                            active_note_images: self.active_note_images,
                            pending_image_requests: self.pending_image_requests,
                            sync_image_load: self.sync_diagram_render,
                            allow_remote_images: self.allow_remote_images,
                            dark: self.dark,
                            dpr: self.dpr,
                            block_id: blk.id,
                            editing_eq_preview: self.editing_eq_preview,
                            editing_caret: self.editing_caret,
                            max_inline_img_h: MAX_INLINE_IMG_HEIGHT,
                        };
                        wrap_rich_text(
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
                            Some(&mut ictx),
                        )
                    };
                    apply_lines_align(&mut lines, inner_x, inner_w, blk.align);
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
                if let Some((slot, col)) = bg_tint_slot {
                    self.decors[slot] = DrawDecor::BlockBgTint {
                        rect: Rect::new(x - 4.0, bg_start_y - 2.0, avail_w + 8.0, (start_y + h - bg_start_y + 4.0).max(24.0)),
                        color_name: col,
                    };
                }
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
                    x,
                    w: avail_w,
                    y: start_y,
                    h: 42.0,
                    gutter_rect,
                    fold_rect: (!blk.children.is_empty()).then(|| Rect::new(23.0, start_y, 14.0, 22.0)),
                    is_folded: blk.folded,
                    is_empty_para: false,
                    plain_text,
                    anchor_id,
                    checkbox_rect: None,
                    timer_rect: None,
                    fallback_offset: 0,
                });
                y += pad_y;
                if !blk.text.is_empty() || blk.children.is_empty() {
                    let mut lines = {
                        let mut ictx = InlineLayoutCtx {
                            math_cache: self.math_cache,
                            image_cache: self.image_cache,
                            active_note_images: self.active_note_images,
                            pending_image_requests: self.pending_image_requests,
                            sync_image_load: self.sync_diagram_render,
                            allow_remote_images: self.allow_remote_images,
                            dark: self.dark,
                            dpr: self.dpr,
                            block_id: blk.id,
                            editing_eq_preview: self.editing_eq_preview,
                            editing_caret: self.editing_caret,
                            max_inline_img_h: MAX_INLINE_IMG_HEIGHT,
                        };
                        wrap_rich_text(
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
                            Some(&mut ictx),
                        )
                    };
                    apply_lines_align(&mut lines, inner_x, inner_w, blk.align);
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
                if let Some((slot, col)) = bg_tint_slot {
                    self.decors[slot] = DrawDecor::BlockBgTint {
                        rect: Rect::new(x - 4.0, bg_start_y - 2.0, avail_w + 8.0, (start_y + h - bg_start_y + 4.0).max(24.0)),
                        color_name: col,
                    };
                }
                return start_y + h;
            }
            BlockKind::Code { lang, .. } => {
                let c_fold = Rect::new(23.0, y + 4.0, 14.0, 22.0);
                let resolved_lang = resolve_effective_code_lang(lang, &blk.text.text);
                if blk.folded {
                    let card_h = 34.0;
                    let line_cnt = blk.text.text.lines().count().max(1);
                    let lbl = if resolved_lang.explicit_plain || resolved_lang.lang.is_empty() {
                        format!("代码块 · 已折叠 {line_cnt} 行")
                    } else if resolved_lang.auto_detected {
                        format!(
                            "自动 · {} · 已折叠 {line_cnt} 行",
                            code_lang_display_label(&resolved_lang.lang)
                        )
                    } else {
                        format!(
                            "{} · 已折叠 {line_cnt} 行",
                            code_lang_display_label(&resolved_lang.lang)
                        )
                    };
                    self.decors.push(DrawDecor::FoldBadge {
                        block_id: blk.id,
                        rect: Rect::new(x, y + 4.0, avail_w.min(220.0), 24.0),
                        label: lbl,
                    });
                    y = start_y + card_h;
                    self.blocks.push(BlockHit {
                        block_id: blk.id,
                        x,
                        w: avail_w,
                        y: start_y,
                        h: card_h,
                        gutter_rect,
                        fold_rect: Some(c_fold),
                        is_folded: true,
                        is_empty_para: false,
                        plain_text,
                        anchor_id,
                        checkbox_rect: None,
                        timer_rect: None,
                        fallback_offset: 0,
                    });
                } else {
                    let diag_kind = detect_diagram_kind(lang);
                    let is_diagram_editing = diag_kind.is_some()
                        && !self.read_only
                        && (self.session.current_block_id() == blk.id
                            || self.diagram_force_source.contains(&blk.id));
                    let show_code = diag_kind.is_none() || is_diagram_editing;

                    if show_code {
                        let top_pad = 34.0;
                        let bot_pad = 10.0;
                        let side_pad = 12.0;
                        let eff_lang = resolved_lang.lang.as_str();
                        let hl_key = highlight_cache_key(&blk.text.text, eff_lang, self.dark);
                        if !self.highlight_cache.contains_key(&(blk.id, hl_key)) {
                            if self.highlight_cache.len() >= MAX_HIGHLIGHT_CACHE {
                                self.highlight_cache.clear();
                            }
                            let spans = highlight_code_spans(&blk.text.text, eff_lang, self.dark);
                            self.highlight_cache.insert((blk.id, hl_key), spans);
                        }
                        let hl_spans = self
                            .highlight_cache
                            .get(&(blk.id, hl_key))
                            .map_or(&[][..], Vec::as_slice);
                        let code_lines = wrap_code_text(
                            frame,
                            blk.id,
                            &blk.text.text,
                            x + side_pad,
                            y + top_pad,
                            (avail_w - side_pad * 2.0).max(60.0),
                            Font::mono(13.0),
                            20.0,
                            hl_spans,
                        );
                        let inner_end = code_lines
                            .last()
                            .map_or(y + top_pad + 20.0, |l| l.y + l.h);
                        self.lines.extend(code_lines);
                        let card_h = (inner_end + bot_pad - start_y).max(52.0);
                        let card_r = Rect::new(x, start_y, avail_w, card_h);
                        let lang_label = if resolved_lang.explicit_plain {
                            "纯文本 ▾".to_string()
                        } else if resolved_lang.auto_detected {
                            format!(
                                "自动 · {} ▾",
                                code_lang_display_label(&resolved_lang.lang)
                            )
                        } else if resolved_lang.lang.is_empty() {
                            "纯文本 ▾".to_string()
                        } else {
                            format!("{} ▾", code_lang_display_label(&resolved_lang.lang))
                        };
                        let lang_w = frame.measure_line(
                            Font::ui(10.5).weight(FontWeight::MEDIUM),
                            &lang_label,
                            TextDirection::Ltr,
                        ) + 16.0;
                        let lang_rect = Rect::new(x + 8.0, start_y + 4.0, lang_w.max(54.0), 18.0);
                        let copy_w = 40.0;
                        let copy_rect = Rect::new(x + avail_w - copy_w - 8.0, start_y + 4.0, copy_w, 18.0);
                        let (toggle_rect, toggle_label) = if diag_kind.is_some() {
                            let tl = "收起源码";
                            let tw = 58.0;
                            (
                                Some(Rect::new(copy_rect.x - tw - 6.0, start_y + 4.0, tw, 18.0)),
                                Some(tl),
                            )
                        } else {
                            (None, None)
                        };
                        if !self.read_only {
                            let hit_lang_rect = Rect::new(
                                lang_rect.x - 4.0,
                                lang_rect.y - 4.0,
                                lang_rect.w + 8.0,
                                lang_rect.h + 8.0,
                            );
                            self.code_actions.push(CodeActionHit {
                                rect: hit_lang_rect,
                                action: CodeHitAction::OpenLangMenu(
                                    blk.id,
                                    lang_rect.x,
                                    lang_rect.y,
                                    lang_rect.bottom(),
                                ),
                            });
                        }
                        self.code_actions.push(CodeActionHit {
                            rect: copy_rect,
                            action: CodeHitAction::CopyCode(blk.text.text.clone()),
                        });
                        if let Some(tr) = toggle_rect {
                            self.code_actions.push(CodeActionHit {
                                rect: tr,
                                action: CodeHitAction::ToggleDiagramSource(blk.id, true),
                            });
                        }
                        self.decors.push(DrawDecor::CodeCard {
                            rect: card_r,
                            lang_label,
                            auto_detected: resolved_lang.auto_detected,
                            lang_rect,
                            copy_rect,
                            toggle_rect,
                            toggle_label,
                        });
                        y = start_y + card_h;
                    }

                    if let Some(kind) = diag_kind {
                        if show_code {
                            y += 6.0;
                        }
                        let diag_max_w = (avail_w - 28.0).max(160.0);
                        let d_key = diagram_cache_key(kind, &blk.text.text, self.dark, diag_max_w, self.dpr);
                        self.active_diagram_keys.insert(d_key);
                        if !self.diagram_cache.contains_key(&d_key) {
                            if self.sync_diagram_render {
                                if self.diagram_cache.len() >= MAX_DIAGRAM_CACHE {
                                    self.diagram_cache.clear();
                                    *self.diagram_cache_bytes = 0;
                                }
                                let res = kejian_notes::render_diagram_svg(
                                    kind,
                                    &blk.text.text,
                                    self.dark,
                                    diag_max_w,
                                )
                                .and_then(|d| {
                                    kejian_notes::rasterize_svg_to_rgba(
                                        &d.svg,
                                        diag_max_w,
                                        560.0,
                                        self.dpr,
                                    )
                                    .map(|bmp| (bmp, d.prefer_light_paper))
                                });
                                match res {
                                    Ok((bmp, pl)) => {
                                        let arc_bmp = Arc::new(bmp);
                                        *self.diagram_cache_bytes = self
                                            .diagram_cache_bytes
                                            .saturating_add(arc_bmp.rgba.len());
                                        if self.diagram_last_ready.len() >= MAX_DIAGRAM_LAST_READY {
                                            self.diagram_last_ready.clear();
                                        }
                                        self.diagram_last_ready
                                            .insert(blk.id, (Arc::clone(&arc_bmp), pl));
                                        self.diagram_cache
                                            .insert(d_key, DiagramCacheEntry::Ready(arc_bmp, pl));
                                    }
                                    Err(err) => {
                                        self.diagram_cache
                                            .insert(d_key, DiagramCacheEntry::Error(err));
                                    }
                                }
                            } else {
                                // 正在编辑源码的图表块加 300ms 防抖，防止每击键并行渲染全部中间态
                                let should_dispatch = if show_code {
                                    let now = Instant::now();
                                    match self.diagram_debounce.get(&blk.id).copied() {
                                        Some((pending_key, due)) if pending_key == d_key => {
                                            if now >= due {
                                                self.diagram_debounce.remove(&blk.id);
                                                true
                                            } else {
                                                false
                                            }
                                        }
                                        _ => {
                                            self.diagram_debounce.insert(
                                                blk.id,
                                                (
                                                    d_key,
                                                    now + Duration::from_millis(
                                                        DIAGRAM_EDIT_DEBOUNCE_MS,
                                                    ),
                                                ),
                                            );
                                            false
                                        }
                                    }
                                } else {
                                    self.diagram_debounce.remove(&blk.id);
                                    true
                                };
                                if should_dispatch {
                                    if self.diagram_cache.len() >= MAX_DIAGRAM_CACHE {
                                        self.diagram_cache.clear();
                                        *self.diagram_cache_bytes = 0;
                                    }
                                    self.diagram_cache
                                        .insert(d_key, DiagramCacheEntry::Pending);
                                    self.pending_diagram_requests.push(DiagramRenderRequest {
                                        key: d_key,
                                        kind,
                                        source: blk.text.text.clone(),
                                        dark: self.dark,
                                        max_w: diag_max_w,
                                        dpr: self.dpr,
                                    });
                                }
                            }
                        } else {
                            self.diagram_debounce.remove(&blk.id);
                            if let Some(DiagramCacheEntry::Ready(bmp, pl)) =
                                self.diagram_cache.get(&d_key)
                            {
                                let already_same = self
                                    .diagram_last_ready
                                    .get(&blk.id)
                                    .is_some_and(|(old, old_pl)| {
                                        Arc::ptr_eq(old, bmp) && *old_pl == *pl
                                    });
                                if !already_same {
                                    if self.diagram_last_ready.len() >= MAX_DIAGRAM_LAST_READY
                                        && !self.diagram_last_ready.contains_key(&blk.id)
                                    {
                                        self.diagram_last_ready.clear();
                                    }
                                    self.diagram_last_ready
                                        .insert(blk.id, (Arc::clone(bmp), *pl));
                                }
                            }
                        }

                        let (body_h, is_pending, err_msg, prefer_light) =
                            match self.diagram_cache.get(&d_key) {
                                Some(DiagramCacheEntry::Ready(bmp, pl)) => {
                                    ((bmp.logical_h + 20.0).clamp(64.0, 580.0), false, None, *pl)
                                }
                                Some(DiagramCacheEntry::Error(e)) => {
                                    if let Some((bmp, pl)) = self.diagram_last_ready.get(&blk.id) {
                                        (
                                            (bmp.logical_h + 20.0).clamp(64.0, 580.0),
                                            false,
                                            Some(e.clone()),
                                            *pl,
                                        )
                                    } else {
                                        (72.0, false, Some(e.clone()), false)
                                    }
                                }
                                Some(DiagramCacheEntry::Pending) | None => {
                                    if let Some((bmp, pl)) = self.diagram_last_ready.get(&blk.id) {
                                        (
                                            (bmp.logical_h + 20.0).clamp(64.0, 580.0),
                                            true,
                                            None,
                                            *pl,
                                        )
                                    } else {
                                        (84.0, true, None, false)
                                    }
                                }
                            };
                        let d_card_h = 28.0 + body_h;
                        let d_card_r = Rect::new(x, y, avail_w, d_card_h);
                        let (lang_rect, lang_badge, copy_rect, toggle_rect, toggle_label) =
                            if !show_code {
                                let cp_r = Rect::new(x + avail_w - 48.0, y + 5.0, 40.0, 18.0);
                                let (tg_r, tg_l) = if !self.read_only {
                                    (Some(Rect::new(cp_r.x - 64.0, y + 5.0, 58.0, 18.0)), Some("编辑源码"))
                                } else {
                                    (None, None)
                                };
                                let lb_txt = format!("{} ▾", code_lang_display_label(lang));
                                let lb_w = frame.measure_line(Font::ui(10.5).weight(FontWeight::MEDIUM), &lb_txt, TextDirection::Ltr) + 16.0;
                                let lb_x = tg_r.map_or(cp_r.x, |r| r.x) - lb_w - 6.0;
                                let lb_r = Rect::new(lb_x, y + 5.0, lb_w, 18.0);
                                if !self.read_only {
                                    self.code_actions.push(CodeActionHit {
                                        rect: Rect::new(d_card_r.x, d_card_r.y + 28.0, d_card_r.w, body_h),
                                        action: CodeHitAction::EnterDiagramEdit(blk.id),
                                    });
                                    self.code_actions.push(CodeActionHit {
                                        rect: lb_r,
                                        action: CodeHitAction::OpenLangMenu(
                                            blk.id,
                                            lb_r.x,
                                            lb_r.y,
                                            lb_r.bottom(),
                                        ),
                                    });
                                }
                                if let Some(tr) = tg_r {
                                    self.code_actions.push(CodeActionHit {
                                        rect: tr,
                                        action: CodeHitAction::ToggleDiagramSource(blk.id, false),
                                    });
                                }
                                self.code_actions.push(CodeActionHit {
                                    rect: cp_r,
                                    action: CodeHitAction::CopyCode(blk.text.text.clone()),
                                });
                                (Some(lb_r), Some(lb_txt), Some(cp_r), tg_r, tg_l)
                            } else {
                                (None, None, None, None, None)
                            };
                        self.decors.push(DrawDecor::DiagramCard {
                            rect: d_card_r,
                            label: diagram_kind_label(kind).to_string(),
                            cache_key: d_key,
                            last_ready_block: Some(blk.id),
                            is_pending,
                            err_msg,
                            prefer_light_paper: prefer_light,
                            lang_rect,
                            lang_badge,
                            copy_rect,
                            toggle_rect,
                            toggle_label,
                        });
                        y = d_card_r.bottom();
                    }

                    let total_h = (y - start_y).max(40.0);
                    self.blocks.push(BlockHit {
                        block_id: blk.id,
                        x,
                        w: avail_w,
                        y: start_y,
                        h: total_h,
                        gutter_rect,
                        fold_rect: Some(c_fold),
                        is_folded: false,
                        is_empty_para: false,
                        plain_text,
                        anchor_id,
                        checkbox_rect: None,
                        timer_rect: None,
                        fallback_offset: 0,
                    });
                }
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
                    x,
                    w: avail_w,
                    y: start_y,
                    h,
                    gutter_rect: Rect::new(4.0, start_y, 18.0, h),
                    fold_rect: None,
                    is_folded: false,
                    is_empty_para: false,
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
                    x,
                    w: avail_w,
                    y: start_y,
                    h: (y - start_y).max(32.0),
                    gutter_rect,
                    fold_rect: (!blk.children.is_empty()).then(|| Rect::new(23.0, start_y, 14.0, 22.0)),
                    is_folded: blk.folded,
                    is_empty_para: false,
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
                ..
            } => {
                let remote_blocked = !self.allow_remote_images
                    && crate::remote_image::is_remote_image_url(src);
                let natural = if remote_blocked {
                    None
                } else {
                    self.active_note_images.insert(src.clone());
                    self.image_cache.get_dims_or_queue(
                        src,
                        self.sync_diagram_render,
                        self.pending_image_requests,
                        self.active_note_images,
                    )
                };
                let max_w = avail_w.max(MIN_IMG_WIDTH);
                let (box_rect, img_rect) = if let Some((iw, ih)) = natural {
                    let aspect = ih.max(1) as f32 / iw.max(1) as f32;
                    let (mut tw, mut th) = if let Some(w) = width {
                        let cw = w.clamp(MIN_IMG_WIDTH, max_w);
                        (cw, (cw * aspect).max(24.0))
                    } else {
                        let cw = (iw as f32).clamp(MIN_IMG_WIDTH, max_w);
                        (cw, (cw * aspect).max(24.0))
                    };
                    let max_h = if width.is_some() {
                        MAX_IMG_RESIZED_HEIGHT
                    } else {
                        MAX_IMG_DEFAULT_HEIGHT
                    };
                    if th > max_h {
                        let s = max_h / th;
                        tw = (tw * s).max(MIN_IMG_WIDTH);
                        th = max_h;
                    }
                    let img_x = match blk.align {
                        Align::Center => x + (avail_w - tw).max(0.0) * 0.5,
                        Align::Right => x + (avail_w - tw).max(0.0),
                        Align::Left | Align::Justify => x,
                    };
                    let r = Rect::new(img_x, y + 2.0, tw, th);
                    (r, Some(r))
                } else {
                    let pw = width
                        .unwrap_or_else(|| avail_w.min(460.0))
                        .clamp(120.0, avail_w.max(120.0));
                    let img_x = match blk.align {
                        Align::Center => x + (avail_w - pw).max(0.0) * 0.5,
                        Align::Right => x + (avail_w - pw).max(0.0),
                        Align::Left | Align::Justify => x,
                    };
                    let ph = Rect::new(img_x, y + 2.0, pw, 72.0);
                    (ph, None)
                };
                let hh = 34.0_f32.min((box_rect.h - 8.0).max(16.0));
                let hy = box_rect.y + (box_rect.h - hh) * 0.5;
                self.images.push(ImageHit {
                    block_id: blk.id,
                    box_rect,
                    avail_w: max_w,
                    left_handle: Rect::new(box_rect.x - 4.0, hy, 12.0, hh),
                    right_handle: Rect::new(box_rect.right() - 8.0, hy, 12.0, hh),
                    corner_handle: Rect::new(box_rect.right() - 8.0, box_rect.bottom() - 8.0, 12.0, 12.0),
                });
                y = box_rect.bottom() + 4.0;
                let (caption_x, caption_baseline) = if let Some(cap) = caption
                    && !cap.is_empty()
                {
                    let cm = frame.metrics(Font::ui(12.0));
                    let base = y + (18.0 - cm.ascent - cm.descent) * 0.5 + cm.ascent;
                    y += 18.0;
                    (box_rect.x + 2.0, base)
                } else {
                    (box_rect.x, y)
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
                    x,
                    w: avail_w,
                    y: start_y,
                    h: (y - start_y).max(40.0),
                    gutter_rect,
                    fold_rect: None,
                    is_folded: false,
                    is_empty_para: false,
                    plain_text: caption.clone().unwrap_or_default(),
                    anchor_id,
                    checkbox_rect: None,
                    timer_rect: None,
                    fallback_offset: 0,
                });
            }
            BlockKind::Grid => {
                let cols: Vec<(usize, &Block, f32)> = blk
                    .children
                    .iter()
                    .enumerate()
                    .filter_map(|(i, c)| match c.kind {
                        BlockKind::Column { ratio } => Some((i, c, ratio.max(0.1))),
                        _ => None,
                    })
                    .collect();
                if cols.len() >= 2 && avail_w >= 160.0 {
                    let cols_len = cols.len();
                    let col_gap = if cols_len >= 4 { 8.0 } else { 12.0 };
                    let inner_w = (avail_w - col_gap * (cols_len - 1) as f32).max(96.0);
                    let sum_r: f32 = cols.iter().map(|(_, _, r)| *r).sum();
                    let col_top = y + 4.0;
                    let mut cx = x;
                    let mut max_y = col_top + 24.0;
                    let mut div_xs = Vec::with_capacity(cols_len.saturating_sub(1));
                    let mut col_slots = Vec::with_capacity(cols_len);
                    for (pos, (ci, col_blk, r)) in cols.into_iter().enumerate() {
                        let cw = (inner_w * (r / sum_r.max(0.1))).max(44.0);
                        let slot = self.columns.len();
                        self.columns.push(ColumnHit {
                            rect: Rect::new(cx, col_top, cw, 24.0),
                            col_id: col_blk.id,
                        });
                        col_slots.push(slot);
                        let col_end = self.layout_block(
                            frame,
                            &blk.children,
                            ci,
                            col_blk,
                            cx,
                            cw,
                            col_top,
                            list_depth,
                            muted,
                        );
                        max_y = max_y.max(col_end);
                        if pos + 1 < cols_len {
                            div_xs.push(cx + cw + col_gap * 0.5);
                        }
                        cx += cw + col_gap;
                    }
                    let col_h = (max_y - col_top).max(24.0);
                    for slot in col_slots {
                        self.columns[slot].rect.h = col_h;
                    }
                    for dx in div_xs {
                        self.decors.push(DrawDecor::ColumnDivider {
                            x: dx,
                            y: col_top,
                            h: col_h,
                        });
                    }
                    return max_y + 4.0;
                }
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
            BlockKind::Column { .. } => {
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
            BlockKind::Raw { tag, xml } if database::is_inline_db_tag(tag) => {
                y = self.layout_inline_db(frame, blk.id, xml, x, avail_w, y);
                self.blocks.push(BlockHit {
                    block_id: blk.id,
                    x,
                    w: avail_w,
                    y: start_y,
                    h: (y - start_y).max(40.0),
                    gutter_rect,
                    fold_rect: None,
                    is_folded: false,
                    is_empty_para: false,
                    plain_text: "内联数据库".into(),
                    anchor_id,
                    checkbox_rect: None,
                    timer_rect: None,
                    fallback_offset: 0,
                });
            }
            BlockKind::Raw { tag, .. } if database::is_inline_toc_tag(tag) => {
                y = self.layout_toc(x, avail_w, y);
                self.blocks.push(BlockHit {
                    block_id: blk.id,
                    x,
                    w: avail_w,
                    y: start_y,
                    h: (y - start_y).max(40.0),
                    gutter_rect,
                    fold_rect: None,
                    is_folded: false,
                    is_empty_para: false,
                    plain_text: "文档目录".into(),
                    anchor_id,
                    checkbox_rect: None,
                    timer_rect: None,
                    fallback_offset: 0,
                });
            }
            BlockKind::Countdown(cd) => {
                y = self.layout_countdown(cd, x, avail_w, y);
                self.blocks.push(BlockHit {
                    block_id: blk.id,
                    x,
                    w: avail_w,
                    y: start_y,
                    h: (y - start_y).max(52.0),
                    gutter_rect,
                    fold_rect: None,
                    is_folded: false,
                    is_empty_para: false,
                    plain_text: format!("倒计时 {}", cd.date),
                    anchor_id,
                    checkbox_rect: None,
                    timer_rect: None,
                    fallback_offset: 0,
                });
            }
            other => {
                let label = match other {
                    BlockKind::SubPageList => "子页面列表",
                    BlockKind::Html(h) => h.filename(),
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
                    x,
                    w: avail_w,
                    y: start_y,
                    h: 34.0,
                    gutter_rect,
                    fold_rect: None,
                    is_folded: false,
                    is_empty_para: false,
                    plain_text: label.to_string(),
                    anchor_id,
                    checkbox_rect: None,
                    timer_rect: None,
                    fallback_offset: 0,
                });
            }
        }

        // 递归渲染嵌套子块（缩进列表、标题折叠子树等）
        if blk.folded && !blk.children.is_empty() {
            let cnt = blk.children.len();
            self.decors.push(DrawDecor::FoldBadge {
                block_id: blk.id,
                rect: Rect::new(x + INDENT_STEP, y + 2.0, 92.0, 20.0),
                label: format!("… 已折叠 {cnt} 项"),
            });
            y += 24.0;
        } else if !blk.children.is_empty() {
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

        if let Some((slot, col)) = bg_tint_slot {
            self.decors[slot] = DrawDecor::BlockBgTint {
                rect: Rect::new(x - 4.0, bg_start_y - 2.0, avail_w + 8.0, (y - bg_start_y + 4.0).max(24.0)),
                color_name: col,
            };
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
        let lines = {
            let mut ictx = InlineLayoutCtx {
                math_cache: self.math_cache,
                image_cache: self.image_cache,
                active_note_images: self.active_note_images,
                pending_image_requests: self.pending_image_requests,
                sync_image_load: self.sync_diagram_render,
                allow_remote_images: self.allow_remote_images,
                dark: self.dark,
                dpr: self.dpr,
                block_id: blk.id,
                editing_eq_preview: self.editing_eq_preview,
                editing_caret: self.editing_caret,
                max_inline_img_h: MAX_INLINE_IMG_HEIGHT,
            };
            wrap_rich_text(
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
                Some(&mut ictx),
            )
        };
        let end_y = lines.last().map_or(y + line_h, |l| l.y + l.h);
        self.lines.extend(lines);
        end_y
    }

    fn layout_toc(&mut self, x: f32, avail_w: f32, y: f32) -> f32 {
        let outline = self.session.live_outline();
        let header_h = 30.0;
        let row_h = 22.0;
        let mut items = Vec::with_capacity(outline.len());
        let mut iy = y + header_h;
        if outline.is_empty() {
            iy += 24.0;
        } else {
            for (bid, lvl, text) in outline {
                let ir = Rect::new(x + 8.0, iy, (avail_w - 16.0).max(40.0), row_h);
                let label = if text.trim().is_empty() {
                    "(未命名标题)".to_string()
                } else {
                    text
                };
                self.tocs.push(TocHit {
                    rect: ir,
                    block_id: bid,
                });
                items.push((ir, lvl, label));
                iy += row_h + 2.0;
            }
        }
        let h = (iy - y + 8.0).max(52.0);
        self.decors.push(DrawDecor::TocCard {
            rect: Rect::new(x, y, avail_w, h),
            items,
        });
        y + h
    }

    fn layout_countdown(
        &mut self,
        cd: &Countdown,
        x: f32,
        avail_w: f32,
        y: f32,
    ) -> f32 {
        let h = 58.0;
        let (headline, detail) = if cd.by_date && !cd.date.trim().is_empty() {
            let target_str = format!(
                "{} {}",
                cd.date.trim(),
                if cd.time.trim().is_empty() {
                    "00:00"
                } else {
                    cd.time.trim()
                }
            );
            let parsed = chrono::NaiveDateTime::parse_from_str(&target_str, "%Y-%m-%d %H:%M")
                .ok()
                .and_then(|dt| dt.and_local_timezone(chrono::Local).single());
            if let Some(target) = parsed {
                let secs = (target - chrono::Local::now()).num_seconds();
                if secs >= 0 {
                    let days = secs / 86_400;
                    let hours = (secs % 86_400) / 3_600;
                    let mins = (secs % 3_600) / 60;
                    (
                        format!("⏳ 剩余 {days} 天 {hours:02} 小时 {mins:02} 分"),
                        format!("目标时间：{target_str}"),
                    )
                } else {
                    let days = (-secs) / 86_400;
                    (
                        format!("⏳ 已过去 {days} 天"),
                        format!("目标时间：{target_str}"),
                    )
                }
            } else {
                (
                    format!("⏳ {} 天 {:02} 小时 {:02} 分", cd.dhms[0], cd.dhms[1], cd.dhms[2]),
                    format!("目标日期：{target_str}"),
                )
            }
        } else {
            let secs = cd.duration.max(0.0) as u64;
            let days = secs / 86_400;
            let hours = (secs % 86_400) / 3_600;
            let mins = (secs % 3_600) / 60;
            (
                format!("⏳ {days} 天 {hours:02} 小时 {mins:02} 分"),
                "固定时长倒计时".to_string(),
            )
        };
        self.decors.push(DrawDecor::CountdownCard {
            rect: Rect::new(x, y, avail_w, h),
            headline,
            detail,
        });
        y + h
    }

    fn layout_inline_db(
        &mut self,
        frame: &mut Frame<'_>,
        block_id: BlockId,
        xml: &str,
        x: f32,
        avail_w: f32,
        y: f32,
    ) -> f32 {
        let mut xh = DefaultHasher::new();
        xml.hash(&mut xh);
        let xml_hash = xh.finish();
        let base_opt = match self.db_parse_cache.get(&block_id) {
            Some((h, cached)) if *h == xml_hash => Some(cached.clone()),
            _ => {
                let parsed = database::parse_inline_db(xml);
                if let Some(ref b) = parsed {
                    self.db_parse_cache.insert(block_id, (xml_hash, b.clone()));
                }
                parsed
            }
        };
        let Some(base) = base_opt else {
            let r = Rect::new(x, y, avail_w, 38.0);
            self.decors.push(DrawDecor::PlaceholderCard {
                rect: r,
                label: "数据库块解析失败".into(),
            });
            return y + 38.0;
        };
        let Some(table) = base.tables.first() else {
            return y + 34.0;
        };
        let active_v_idx = self
            .db_active_view
            .get(&block_id)
            .copied()
            .unwrap_or(0)
            .min(table.views.len().saturating_sub(1));
        let Some(view) = table.views.get(active_v_idx) else {
            return y + 34.0;
        };

        let header_h = 38.0;
        let pad = 8.0;
        let tab_font = Font::ui(11.5).weight(FontWeight::MEDIUM);

        // 顶部工具条：标题 + 视图切换页签 + "+ 新建行" + "列/公式"
        let insp_w = 68.0;
        let add_w = 66.0;
        let inspector_rect = Rect::new(x + avail_w - pad - insp_w, y + 7.0, insp_w, 24.0);
        let add_row_rect = Rect::new(inspector_rect.x - 6.0 - add_w, y + 7.0, add_w, 24.0);
        self.db_hits.push(DbWidgetHit {
            rect: add_row_rect,
            block_id,
            action: DbAction::AddRow,
        });
        self.db_hits.push(DbWidgetHit {
            rect: inspector_rect,
            block_id,
            action: DbAction::OpenInspector,
        });

        let title_font = Font::ui(12.5).weight(FontWeight::SEMIBOLD);
        let title_w = frame.measure_line(title_font, &table.name, TextDirection::Ltr).min(180.0);
        let mut tx = x + pad + title_w + 18.0;
        let mut view_tabs = Vec::with_capacity(table.views.len());
        for (vi, v) in table.views.iter().enumerate() {
            let vw = (frame.measure_line(tab_font, &v.name, TextDirection::Ltr) + 18.0).max(52.0);
            if tx + vw <= add_row_rect.x - 6.0 {
                let vr = Rect::new(tx, y + 7.0, vw, 24.0);
                self.db_hits.push(DbWidgetHit {
                    rect: vr,
                    block_id,
                    action: DbAction::SwitchView(vi),
                });
                view_tabs.push((vr, v.name.clone(), vi == active_v_idx));
                tx += vw + 4.0;
            }
        }

        let body_y = y + header_h;
        let body_w = (avail_w - pad * 2.0).max(120.0);
        let body_x = x + pad;

        let (body, body_h) = if view.kind == ViewKind::Kanban {
            let lanes = database::query::kanban(&base, table, view);
            let status_field = view.opts.stack.and_then(|fid| table.field(fid));
            let visible_lanes: Vec<(Option<database::OptId>, Vec<usize>)> = lanes
                .into_iter()
                .filter(|(opt, recs)| opt.is_some() || !recs.is_empty())
                .collect();
            let lane_count = visible_lanes.len().max(1);
            let gap = 8.0;
            let col_w = ((body_w - gap * (lane_count.saturating_sub(1)) as f32) / lane_count as f32)
                .max(110.0);
            let title_field = table.fields.first();
            let hours_field = table.fields.iter().find(|f| f.ty == FieldType::Number);
            let formula_field = table.fields.iter().find(|f| f.ty == FieldType::Formula);
            let mut cols = Vec::with_capacity(visible_lanes.len());
            let mut max_col_h = 84.0f32;

            for (li, (opt_id, rec_idxs)) in visible_lanes.iter().enumerate() {
                let cx = body_x + li as f32 * (col_w + gap);
                let col_title = match (opt_id, status_field) {
                    (Some(oid), Some(sf)) => sf
                        .opts
                        .options
                        .iter()
                        .find(|o| o.id == *oid)
                        .map_or_else(|| "未命名".into(), |o| o.name.clone()),
                    _ => "未分类".into(),
                };
                let lane_hdr = Rect::new(cx, body_y, col_w, 26.0);
                let mut cy = body_y + 30.0;
                let mut cards = Vec::with_capacity(rec_idxs.len());
                for &ri in rec_idxs {
                    let Some(rec) = table.records.get(ri) else {
                        continue;
                    };
                    let card_title = title_field
                        .map(|f| database::field::display_in(&base, f, rec.get(f.id)))
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "(无标题)".into());
                    let mut parts = Vec::new();
                    if let Some(hf) = hours_field {
                        let s = database::field::display_in(&base, hf, rec.get(hf.id));
                        if !s.is_empty() {
                            parts.push(format!("{s}h"));
                        }
                    }
                    if let Some(ff) = formula_field {
                        let s = database::field::display_in(&base, ff, rec.get(ff.id));
                        if !s.is_empty() {
                            parts.push(format!("¥{s}"));
                        }
                    }
                    let meta = parts.join(" · ");
                    let card_r = Rect::new(cx + 4.0, cy, (col_w - 8.0).max(60.0), 48.0);
                    let adv_r = Rect::new(card_r.right() - 24.0, card_r.y + 6.0, 18.0, 18.0);
                    if let Some(sf) = status_field {
                        self.db_hits.push(DbWidgetHit {
                            rect: adv_r,
                            block_id,
                            action: DbAction::CycleSelect(rec.id, sf.id),
                        });
                    }
                    if let Some(tf) = title_field {
                        let cur_val = database::field::display_in(&base, tf, rec.get(tf.id));
                        self.db_hits.push(DbWidgetHit {
                            rect: Rect::new(card_r.x, card_r.y, (card_r.w - 28.0).max(24.0), card_r.h),
                            block_id,
                            action: DbAction::EditCell {
                                rec_id: rec.id,
                                field_id: tf.id,
                                field_name: tf.name.clone(),
                                current_value: cur_val,
                            },
                        });
                    }
                    cards.push(DbKanbanCard {
                        rect: card_r,
                        title: card_title,
                        meta,
                        advance_rect: adv_r,
                    });
                    cy += 54.0;
                }
                let ch = (cy - body_y + 6.0).max(84.0);
                max_col_h = max_col_h.max(ch);
                cols.push(DbKanbanCol {
                    header_rect: lane_hdr,
                    col_rect: Rect::new(cx, body_y, col_w, ch),
                    title: col_title,
                    count: rec_idxs.len(),
                    cards,
                });
            }
            for col in &mut cols {
                col.col_rect.h = max_col_h;
            }
            (DrawDecorDbBody::Kanban { cols }, max_col_h + 6.0)
        } else {
            let qres = database::query::run(&base, table, view);
            let ncols = table.fields.len().max(1);
            let weights: Vec<f32> = table
                .fields
                .iter()
                .map(|f| match f.ty {
                    FieldType::Text => 1.8,
                    FieldType::MultiSelect => 1.35,
                    FieldType::Checkbox => 0.58,
                    FieldType::Number | FieldType::Currency => 0.72,
                    FieldType::Formula => 1.05,
                    FieldType::Progress => 0.95,
                    _ => 0.95,
                })
                .collect();
            let w_sum: f32 = weights.iter().sum::<f32>().max(1.0);
            let col_ws: Vec<f32> = weights
                .iter()
                .map(|w| (body_w * w / w_sum).max(38.0))
                .collect();
            let scale = body_w / col_ws.iter().sum::<f32>().max(1.0);
            let col_ws: Vec<f32> = col_ws.into_iter().map(|w| w * scale).collect();

            let hdr_h = 28.0;
            let row_h = 30.0;
            let stat_h = 25.0;
            let mut headers = Vec::with_capacity(ncols);
            let mut cx = body_x;
            for (ci, f) in table.fields.iter().enumerate() {
                let cw = col_ws[ci];
                let hr = Rect::new(cx, body_y, cw, hdr_h);
                let sort_label = match view.opts.sorts.iter().find(|s| s.field == f.id) {
                    Some(s) if s.desc => " ↓",
                    Some(_) => " ↑",
                    None => "",
                };
                self.db_hits.push(DbWidgetHit {
                    rect: hr,
                    block_id,
                    action: DbAction::ToggleSort(f.id),
                });
                let hdr_text = if f.ty == FieldType::Formula {
                    format!("ƒ {}", f.name)
                } else {
                    f.name.clone()
                };
                headers.push(DbRenderCell {
                    rect: hr,
                    text: hdr_text,
                    kind: DbCellDrawKind::Header { sort_label },
                });
                cx += cw;
            }

            let mut rows = Vec::with_capacity(qres.records.len());
            let mut ry = body_y + hdr_h;
            for &ri in &qres.records {
                let Some(rec) = table.records.get(ri) else {
                    continue;
                };
                let mut rcells = Vec::with_capacity(ncols);
                let mut rcx = body_x;
                for (ci, f) in table.fields.iter().enumerate() {
                    let cw = col_ws[ci];
                    let cr = Rect::new(rcx, ry, cw, row_h);
                    let val = rec.get(f.id);
                    let (text, kind) = match f.ty {
                        FieldType::Checkbox => {
                            let checked = matches!(val, DbValue::Bool(true));
                            self.db_hits.push(DbWidgetHit {
                                rect: cr,
                                block_id,
                                action: DbAction::ToggleCheckbox(rec.id, f.id),
                            });
                            (String::new(), DbCellDrawKind::Checkbox { checked })
                        }
                        FieldType::SingleSelect | FieldType::MultiSelect => {
                            let (label, slot) = match val {
                                DbValue::Select(ids) if !ids.is_empty() => {
                                    let names: Vec<String> = ids
                                        .iter()
                                        .filter_map(|oid| {
                                            f.opts
                                                .options
                                                .iter()
                                                .find(|o| o.id == *oid)
                                                .map(|o| o.name.clone())
                                        })
                                        .collect();
                                    let slot = f
                                        .opts
                                        .options
                                        .iter()
                                        .find(|o| o.id == ids[0])
                                        .map_or(9, |o| o.color);
                                    (names.join(" · "), slot)
                                }
                                _ => ("—".into(), 9),
                            };
                            self.db_hits.push(DbWidgetHit {
                                rect: cr,
                                block_id,
                                action: DbAction::CycleSelect(rec.id, f.id),
                            });
                            (label, DbCellDrawKind::Pill { color_slot: slot })
                        }
                        FieldType::Progress => {
                            let ratio = match val {
                                DbValue::Number(n) => (*n as f32).clamp(0.0, 1.0),
                                _ => 0.0,
                            };
                            self.db_hits.push(DbWidgetHit {
                                rect: cr,
                                block_id,
                                action: DbAction::EditCell {
                                    rec_id: rec.id,
                                    field_id: f.id,
                                    field_name: f.name.clone(),
                                    current_value: format!("{:.0}", ratio * 100.0),
                                },
                            });
                            (
                                format!("{:.0}%", ratio * 100.0),
                                DbCellDrawKind::Progress { ratio },
                            )
                        }
                        FieldType::Formula => (
                            database::field::display_in(&base, f, val),
                            DbCellDrawKind::Text {
                                muted: false,
                                is_formula: true,
                            },
                        ),
                        _ => {
                            let disp = database::field::display_in(&base, f, val);
                            if !f.ty.computed() {
                                self.db_hits.push(DbWidgetHit {
                                    rect: cr,
                                    block_id,
                                    action: DbAction::EditCell {
                                        rec_id: rec.id,
                                        field_id: f.id,
                                        field_name: f.name.clone(),
                                        current_value: disp.clone(),
                                    },
                                });
                            }
                            (
                                disp,
                                DbCellDrawKind::Text {
                                    muted: false,
                                    is_formula: false,
                                },
                            )
                        }
                    };
                    rcells.push(DbRenderCell {
                        rect: cr,
                        text,
                        kind,
                    });
                    rcx += cw;
                }
                rows.push(rcells);
                ry += row_h;
            }

            let mut stats = Vec::with_capacity(ncols);
            let mut scx = body_x;
            for (ci, f) in table.fields.iter().enumerate() {
                let cw = col_ws[ci];
                let sr = Rect::new(scx, ry, cw, stat_h);
                let text = if let Some(&st) = view.opts.stats.get(&f.id) {
                    let prefix = match st {
                        database::Stat::Sum => "∑ ",
                        database::Stat::Average => "μ ",
                        database::Stat::Checked => "✓ ",
                        _ => "",
                    };
                    format!(
                        "{prefix}{}",
                        database::query::stat(&base, table, f, &qres.records, st)
                    )
                } else {
                    String::new()
                };
                stats.push(DbRenderCell {
                    rect: sr,
                    text,
                    kind: DbCellDrawKind::Stat,
                });
                scx += cw;
            }
            (
                DrawDecorDbBody::Grid {
                    headers,
                    rows,
                    stats,
                },
                (ry + stat_h - body_y) + 6.0,
            )
        };

        let total_h = header_h + body_h + 6.0;
        self.decors.push(DrawDecor::InlineDbCard {
            rect: Rect::new(x, y, avail_w, total_h),
            title: table.name.clone(),
            view_tabs,
            add_row_rect,
            inspector_rect,
            body,
        });
        y + total_h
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
            images: Vec<(Rect, Option<Rect>, String, Option<String>, f32, f32)>,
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
                let mut cell_images = Vec::new();
                for (bi, b) in cell.blocks.iter().enumerate() {
                    if bi > 0 {
                        cy += 2.0;
                    }
                    if let BlockKind::Image {
                        src,
                        caption,
                        width,
                        ..
                    } = &b.kind
                    {
                        let remote_blocked = !self.allow_remote_images
                            && crate::remote_image::is_remote_image_url(src);
                        let natural = if remote_blocked {
                            None
                        } else {
                            self.active_note_images.insert(src.clone());
                            self.image_cache.get_dims_or_queue(
                                src,
                                self.sync_diagram_render,
                                self.pending_image_requests,
                                self.active_note_images,
                            )
                        };
                        let max_w = inner_w.max(24.0);
                        let (box_rect, img_rect) = if let Some((iw, ih)) = natural {
                            let aspect = ih.max(1) as f32 / iw.max(1) as f32;
                            let base_w = width.unwrap_or(iw as f32).clamp(24.0, max_w);
                            let (mut tw, mut th) = (base_w, (base_w * aspect).max(18.0));
                            if th > MAX_TABLE_IMG_HEIGHT {
                                let s = MAX_TABLE_IMG_HEIGHT / th;
                                tw = (tw * s).max(16.0);
                                th = MAX_TABLE_IMG_HEIGHT;
                            }
                            let rr = Rect::new(0.0, cy + 2.0, tw, th);
                            (rr, Some(rr))
                        } else {
                            let pw = width
                                .unwrap_or_else(|| inner_w.min(180.0))
                                .clamp(72.0, max_w);
                            let rr = Rect::new(0.0, cy + 2.0, pw, 48.0);
                            (rr, None)
                        };
                        cy = box_rect.bottom() + 4.0;
                        let (cap_x, cap_base) = if let Some(cap) = caption
                            && !cap.is_empty()
                        {
                            let cm = frame.metrics(Font::ui(11.5));
                            let base = cy + (16.0 - cm.ascent - cm.descent) * 0.5 + cm.ascent;
                            cy += 16.0;
                            (2.0, base)
                        } else {
                            (0.0, cy)
                        };
                        cell_images.push((
                            box_rect,
                            img_rect,
                            src.clone(),
                            caption.clone(),
                            cap_x,
                            cap_base,
                        ));
                        continue;
                    }
                    let font = if is_header {
                        Font::ui(13.0).weight(FontWeight::SEMIBOLD)
                    } else {
                        Font::ui(13.0)
                    };
                    let mut ictx = InlineLayoutCtx {
                        math_cache: self.math_cache,
                        image_cache: self.image_cache,
                        active_note_images: self.active_note_images,
                        pending_image_requests: self.pending_image_requests,
                        sync_image_load: self.sync_diagram_render,
                        allow_remote_images: self.allow_remote_images,
                        dark: self.dark,
                        dpr: self.dpr,
                        block_id: b.id,
                        editing_eq_preview: self.editing_eq_preview,
                        editing_caret: self.editing_caret,
                        max_inline_img_h: MAX_TABLE_INLINE_IMG_HEIGHT,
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
                        Some(&mut ictx),
                    );
                    cy = bl.last().map_or(cy + 19.0, |l| l.y + l.h);
                    cell_lines.extend(bl);
                }
                if cell_lines.is_empty() && cell_images.is_empty() {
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
                    images: cell_images,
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
                line.col_x += dx;
                line.col_w = (cell_w - pad_x * 2.0).max(24.0);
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
            for (box_rect, img_rect, url, caption, cap_x, cap_base) in tc.images {
                self.decors.push(DrawDecor::ImageItem {
                    box_rect: Rect::new(
                        box_rect.x + dx,
                        box_rect.y + dy,
                        box_rect.w,
                        box_rect.h,
                    ),
                    img_rect: img_rect
                        .map(|ir| Rect::new(ir.x + dx, ir.y + dy, ir.w, ir.h)),
                    url,
                    caption,
                    caption_x: cap_x + dx,
                    caption_baseline: cap_base + dy,
                });
            }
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
/// 按水平对齐方式偏移整组视觉行（同步平移 `line.x`、`seg.x` 与逐字 `stops` 命中坐标）。
fn apply_lines_align(lines: &mut [VisualLine], base_x: f32, avail_w: f32, align: Align) {
    if matches!(align, Align::Left | Align::Justify) {
        return;
    }
    for line in lines {
        let line_w = line
            .segments
            .last()
            .map_or(0.0, |s| (s.x + s.w + if s.code_pad { 3.0 } else { 0.0 }) - base_x);
        let slack = (avail_w - line_w).max(0.0);
        let dx = match align {
            Align::Center => slack * 0.5,
            Align::Right => slack,
            Align::Left | Align::Justify => 0.0,
        };
        if dx <= 0.0 {
            continue;
        }
        line.x += dx;
        for seg in &mut line.segments {
            seg.x += dx;
            for (_, sx) in &mut seg.stops {
                *sx += dx;
            }
        }
    }
}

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
    mut inline_ctx: Option<&mut InlineLayoutCtx<'_>>,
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
            col_x: start_x,
            col_w: max_w.max(24.0),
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
                        max_w,
                        inline_ctx.as_deref_mut(),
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
                max_w,
                inline_ctx.as_deref_mut(),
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

    let flush_line = |frame: &mut Frame<'_>,
                      segs: &mut Vec<StyledSegment>,
                      cur_y: &mut f32,
                      lines: &mut Vec<VisualLine>,
                      l_start: usize,
                      l_end: usize| {
        finalize_line_stops(frame, start_x, segs);
        let mut above = metrics.ascent;
        let mut below = metrics.descent;
        let mut has_tall_inline = false;
        for seg in segs.iter() {
            if let Some(ref eq) = seg.inline_math {
                has_tall_inline = true;
                above = above.max(eq.baseline_y + 3.0);
                below = below.max((eq.h - eq.baseline_y) + 3.0);
            }
            if let Some(ref img) = seg.inline_image {
                has_tall_inline = true;
                above = above.max(img.baseline_y + 3.0);
                below = below.max((img.h - img.baseline_y) + 3.0);
            }
        }
        let (actual_h, actual_base) = if has_tall_inline {
            let h = (above + below + 2.0).max(line_h);
            let extra = (h - (above + below)).max(0.0) * 0.5;
            (h, *cur_y + extra + above)
        } else {
            (line_h, *cur_y + baseline_off)
        };
        lines.push(VisualLine {
            block_id,
            y: *cur_y,
            h: actual_h,
            baseline: actual_base,
            x: start_x,
            col_x: start_x,
            col_w: max_w.max(24.0),
            byte_start: l_start,
            byte_end: l_end,
            base_font,
            is_todo_done,
            is_muted,
            is_header,
            segments: std::mem::take(segs),
        });
        *cur_y += actual_h;
    };

    for atom in atoms {
        match atom {
            Atom::Newline {
                byte_at,
                byte_after,
            } => {
                flush_line(
                    frame,
                    &mut cur_segs,
                    &mut cur_y,
                    &mut lines,
                    line_byte_start,
                    byte_at,
                );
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
                fg_override,
                inline_math,
                inline_image,
            } => {
                let extra_pad = if code_pad { 6.0 } else { 0.0 };
                let token_total_w = width + extra_pad;
                let overflows = has_content && (cur_x + token_total_w > max_right);

                if overflows && (is_ascii_word || width <= max_w) {
                    flush_line(
                        frame,
                        &mut cur_segs,
                        &mut cur_y,
                        &mut lines,
                        line_byte_start,
                        line_byte_end,
                    );
                    cur_x = start_x;
                    line_byte_start = byte_start;
                    has_content = false;
                }

                // 若单个超长单词自身宽于 max_w（且非行内公式/行内图片），安全按字符切分
                if inline_math.is_none() && inline_image.is_none() && token_total_w > max_w {
                    let pairs: Vec<(usize, char)> = text.char_indices().collect();
                    let chars: Vec<char> = pairs.iter().map(|&(_, c)| c).collect();
                    let advs = frame.advances(font, &chars);
                    for ((ci, ch), cw) in pairs.into_iter().zip(advs) {
                        let ch_str = &text[ci..ci + ch.len_utf8()];
                        if has_content && cur_x + cw + extra_pad > max_right {
                            flush_line(
                                frame,
                                &mut cur_segs,
                                &mut cur_y,
                                &mut lines,
                                line_byte_start,
                                line_byte_end,
                            );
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
                            fg_override,
                            None,
                            None,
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
                        fg_override,
                        inline_math,
                        inline_image,
                    );
                    line_byte_end = byte_end;
                    has_content = true;
                }
            }
        }
    }

    flush_line(
        frame,
        &mut cur_segs,
        &mut cur_y,
        &mut lines,
        line_byte_start,
        line_byte_end.max(byte_base + rt.len()),
    );

    lines
}

/// 语法高亮代码块专用折行器（保持与 `wrap_rich_text` 一致的精确字节坐标命中能力）。
#[allow(clippy::too_many_arguments)]
fn wrap_code_text(
    frame: &mut Frame<'_>,
    block_id: BlockId,
    code: &str,
    start_x: f32,
    start_y: f32,
    max_w: f32,
    base_font: Font,
    line_h: f32,
    hl_spans: &[CodeHighlightSpan],
) -> Vec<VisualLine> {
    let metrics = frame.metrics(base_font);
    let baseline_off = (line_h - metrics.ascent - metrics.descent) * 0.5 + metrics.ascent;
    if code.is_empty() {
        return vec![VisualLine {
            block_id,
            y: start_y,
            h: line_h,
            baseline: start_y + baseline_off,
            x: start_x,
            col_x: start_x,
            col_w: max_w.max(24.0),
            byte_start: 0,
            byte_end: 0,
            base_font,
            is_todo_done: false,
            is_muted: false,
            is_header: false,
            segments: Vec::new(),
        }];
    }

    let mut atoms: Vec<Atom> = Vec::new();
    let plain_marks = Marks::default();
    let mut push_slice = |slice: &str, base_off: usize, fg: Option<Color>, bold: bool, italic: bool| {
        let mut f = base_font;
        if bold {
            f = f.bold();
        }
        if italic {
            f = f.italic();
        }
        let mut cursor = 0usize;
        for (idx, ch) in slice.char_indices() {
            if ch == '\n' {
                if cursor < idx {
                    let sub = &slice[cursor..idx];
                    let w = frame.measure_line(f, sub, TextDirection::Ltr);
                    atoms.push(Atom::Token {
                        byte_start: base_off + cursor,
                        byte_end: base_off + idx,
                        text: sub.to_string(),
                        font: f,
                        marks: plain_marks.clone(),
                        code_pad: false,
                        width: w,
                        is_ascii_word: false,
                        fg_override: fg,
                        inline_math: None,
                        inline_image: None,
                    });
                }
                let nl_off = base_off + idx;
                atoms.push(Atom::Newline {
                    byte_at: nl_off,
                    byte_after: nl_off + 1,
                });
                cursor = idx + 1;
            }
        }
        if cursor < slice.len() {
            let sub = &slice[cursor..];
            let w = frame.measure_line(f, sub, TextDirection::Ltr);
            atoms.push(Atom::Token {
                byte_start: base_off + cursor,
                byte_end: base_off + slice.len(),
                text: sub.to_string(),
                font: f,
                marks: plain_marks.clone(),
                code_pad: false,
                width: w,
                is_ascii_word: false,
                fg_override: fg,
                inline_math: None,
                inline_image: None,
            });
        }
    };

    if hl_spans.is_empty() {
        push_slice(code, 0, None, false, false);
    } else {
        let mut cur = 0usize;
        for sp in hl_spans {
            if sp.byte_start > cur && code.is_char_boundary(cur) && code.is_char_boundary(sp.byte_start) {
                push_slice(&code[cur..sp.byte_start], cur, None, false, false);
            }
            let s = sp.byte_start.min(code.len());
            let e = sp.byte_end.min(code.len());
            if e > s && code.is_char_boundary(s) && code.is_char_boundary(e) {
                let hex = ((sp.fg[0] as u32) << 16) | ((sp.fg[1] as u32) << 8) | sp.fg[2] as u32;
                let col = Color::hex(hex).alpha(sp.fg[3] as f32 / 255.0);
                push_slice(&code[s..e], s, Some(col), sp.bold, sp.italic);
            }
            cur = cur.max(e);
        }
        if cur < code.len() && code.is_char_boundary(cur) {
            push_slice(&code[cur..], cur, None, false, false);
        }
    }

    let max_right = start_x + max_w.max(24.0);
    let mut lines: Vec<VisualLine> = Vec::new();
    let mut cur_y = start_y;
    let mut cur_x = start_x;
    let mut cur_segs: Vec<StyledSegment> = Vec::new();
    let mut line_byte_start = 0usize;
    let mut line_byte_end = 0usize;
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
                    col_x: start_x,
                    col_w: max_w.max(24.0),
                    byte_start: line_byte_start,
                    byte_end: byte_at,
                    base_font,
                    is_todo_done: false,
                    is_muted: false,
                    is_header: false,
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
                width,
                fg_override,
                ..
            } => {
                if has_content && cur_x + width > max_right {
                    // 按字符切分超长高亮片段
                    let pairs: Vec<(usize, char)> = text.char_indices().collect();
                    let chars: Vec<char> = pairs.iter().map(|&(_, c)| c).collect();
                    let advs = frame.advances(font, &chars);
                    for ((ci, ch), cw) in pairs.into_iter().zip(advs) {
                        let ch_str = &text[ci..ci + ch.len_utf8()];
                        if has_content && cur_x + cw > max_right {
                            finalize_line_stops(frame, start_x, &mut cur_segs);
                            lines.push(VisualLine {
                                block_id,
                                y: cur_y,
                                h: line_h,
                                baseline: cur_y + baseline_off,
                                x: start_x,
                                col_x: start_x,
                                col_w: max_w.max(24.0),
                                byte_start: line_byte_start,
                                byte_end: line_byte_end,
                                base_font,
                                is_todo_done: false,
                                is_muted: false,
                                is_header: false,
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
                            false,
                            fg_override,
                            None,
                            None,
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
                        false,
                        fg_override,
                        None,
                        None,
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
        col_x: start_x,
        col_w: max_w.max(24.0),
        byte_start: line_byte_start,
        byte_end: line_byte_end.max(code.len()),
        base_font,
        is_todo_done: false,
        is_muted: false,
        is_header: false,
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
        fg_override: Option<Color>,
        inline_math: Option<InlineMathDraw>,
        inline_image: Option<InlineImageDraw>,
    },
}

fn is_ascii_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | ':' | '+' | '@')
}

#[allow(clippy::too_many_arguments)]
fn push_tokens(
    frame: &mut Frame<'_>,
    s: &str,
    base_off: usize,
    font: Font,
    marks: &Marks,
    max_w: f32,
    mut inline_ctx: Option<&mut InlineLayoutCtx<'_>>,
    out: &mut Vec<Atom>,
) {
    if !marks.code
        && s.contains("![")
        && let Some(ictx) = inline_ctx.as_deref_mut()
    {
        let imgs = find_inline_markdown_images(s);
        if !imgs.is_empty() {
            let metrics = frame.metrics(font);
            let mut cursor = 0usize;
            for img in imgs {
                if !is_renderable_image_url(img.url, ictx.allow_remote_images) {
                    continue;
                }
                let abs_start = base_off + img.byte_start;
                let abs_end = base_off + img.byte_end;
                if ictx.editing_caret.is_some_and(|p| {
                    p.block == ictx.block_id && p.offset > abs_start && p.offset < abs_end
                }) {
                    continue;
                }
                if img.byte_start > cursor {
                    push_text_tokens(
                        frame,
                        &s[cursor..img.byte_start],
                        base_off + cursor,
                        font,
                        marks,
                        max_w,
                        Some(ictx),
                        out,
                    );
                }
                let url_owned = img.url.to_string();
                ictx.active_note_images.insert(url_owned.clone());
                let natural = ictx.image_cache.get_dims_or_queue(
                    &url_owned,
                    ictx.sync_image_load,
                    ictx.pending_image_requests,
                    ictx.active_note_images,
                );
                let avail_w = max_w.max(24.0);
                let (w, h) = if let Some((iw, ih)) = natural {
                    let aspect = ih.max(1) as f32 / iw.max(1) as f32;
                    let base_w = img.width_hint.unwrap_or(iw as f32).clamp(16.0, avail_w);
                    let mut tw = base_w;
                    let mut th = (tw * aspect).max(16.0);
                    let max_h = ictx.max_inline_img_h.max(24.0);
                    if th > max_h {
                        let scale = max_h / th;
                        tw = (tw * scale).max(16.0);
                        th = max_h;
                    }
                    (tw, th)
                } else if ictx.image_cache.is_pending(&url_owned) {
                    (108.0_f32.min(max_w.max(48.0)), 22.0)
                } else {
                    (148.0_f32.min(max_w.max(48.0)), 22.0)
                };
                let text_h = (metrics.ascent + metrics.descent).max(10.0);
                let baseline_y = if h <= text_h * 1.6 {
                    (h + metrics.ascent - metrics.descent) * 0.5
                } else {
                    (h - metrics.descent).max(metrics.ascent)
                };
                out.push(Atom::Token {
                    byte_start: abs_start,
                    byte_end: abs_end,
                    text: s[img.byte_start..img.byte_end].to_string(),
                    font,
                    marks: marks.clone(),
                    code_pad: false,
                    width: w,
                    is_ascii_word: true,
                    fg_override: None,
                    inline_math: None,
                    inline_image: Some(InlineImageDraw {
                        url: url_owned,
                        w,
                        h,
                        baseline_y,
                    }),
                });
                cursor = img.byte_end;
            }
            if cursor < s.len() {
                push_text_tokens(
                    frame,
                    &s[cursor..],
                    base_off + cursor,
                    font,
                    marks,
                    max_w,
                    Some(ictx),
                    out,
                );
            }
            return;
        }
    }
    push_text_tokens(frame, s, base_off, font, marks, max_w, inline_ctx, out);
}

#[allow(clippy::too_many_arguments)]
fn push_text_tokens(
    frame: &mut Frame<'_>,
    s: &str,
    base_off: usize,
    font: Font,
    marks: &Marks,
    max_w: f32,
    mut inline_ctx: Option<&mut InlineLayoutCtx<'_>>,
    out: &mut Vec<Atom>,
) {
    let code_pad = marks.code;
    let pairs: Vec<(usize, char)> = s.char_indices().collect();
    if pairs.is_empty() {
        return;
    }
    let chars: Vec<char> = pairs.iter().map(|&(_, c)| c).collect();
    let advs = frame.advances(font, &chars);
    let mut i = 0usize;
    while i < pairs.len() {
        let (start, ch) = pairs[i];
        if is_ascii_word_char(ch) {
            let mut j = i + 1;
            let mut width = advs[i];
            while j < pairs.len() && is_ascii_word_char(pairs[j].1) {
                width += advs[j];
                j += 1;
            }
            let end = pairs.get(j).map_or(s.len(), |&(b, _)| b);
            let slice = &s[start..end];
            out.push(Atom::Token {
                byte_start: base_off + start,
                byte_end: base_off + end,
                text: slice.to_string(),
                font,
                marks: marks.clone(),
                code_pad,
                width,
                is_ascii_word: true,
                fg_override: None,
                inline_math: None,
                inline_image: None,
            });
            i = j;
        } else {
            let end = start + ch.len_utf8();
            if ch == '\u{fffc}'
                && let Some(eq_src) = marks.inline.as_ref().and_then(Inline::equation)
            {
                let byte_pos = base_off + start;
                let mut inline_math = None;
                let mut active_src = eq_src;
                let mut width = None;
                if let Some(ictx) = inline_ctx.as_deref_mut() {
                    let eq_pos = Pos::new(ictx.block_id, byte_pos);
                    if let Some((p, draft)) = ictx.editing_eq_preview
                        && *p == eq_pos
                    {
                        active_src = draft.as_str();
                    }
                    let fg_rgb = if ictx.dark {
                        [165, 180, 252]
                    } else {
                        [67, 56, 202]
                    };
                    let (ck, res) = get_or_render_math(
                        ictx.math_cache,
                        active_src,
                        false,
                        (font.size * 1.08).clamp(11.0, 28.0),
                        fg_rgb,
                        max_w.max(60.0),
                        ictx.dpr,
                    );
                    if let Ok(mb) = res {
                        let w = mb.bitmap.logical_w;
                        let h = mb.bitmap.logical_h;
                        width = Some(w);
                        inline_math = Some(InlineMathDraw {
                            cache_key: ck,
                            w,
                            h,
                            baseline_y: mb.baseline_logical_y,
                        });
                    }
                }
                let rendered = render_latex_unicode(active_src);
                let final_w =
                    width.unwrap_or_else(|| frame.measure_line(font, &rendered, TextDirection::Ltr));
                out.push(Atom::Token {
                    byte_start: byte_pos,
                    byte_end: base_off + end,
                    text: rendered,
                    font,
                    marks: marks.clone(),
                    code_pad: true,
                    width: final_w,
                    is_ascii_word: true,
                    fg_override: None,
                    inline_math,
                    inline_image: None,
                });
            } else {
                let (display, width) = if ch == '\u{fffc}' {
                    (" ", frame.measure_line(font, " ", TextDirection::Ltr))
                } else {
                    (&s[start..end], advs[i])
                };
                out.push(Atom::Token {
                    byte_start: base_off + start,
                    byte_end: base_off + end,
                    text: display.to_string(),
                    font,
                    marks: marks.clone(),
                    code_pad,
                    width,
                    is_ascii_word: false,
                    fg_override: None,
                    inline_math: None,
                    inline_image: None,
                });
            }
            i += 1;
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
    fg_override: Option<Color>,
    inline_math: Option<InlineMathDraw>,
    inline_image: Option<InlineImageDraw>,
) {
    let is_atomic = inline_math.is_some()
        || inline_image.is_some()
        || marks.inline.as_ref().and_then(Inline::equation).is_some();
    if !is_atomic
        && let Some(last) = segs.last_mut()
        && last.marks == *marks
        && last.font == font
        && last.byte_end == byte_start
        && last.code_pad == code_pad
        && last.fg_override == fg_override
        && last.inline_math.is_none()
        && last.inline_image.is_none()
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
        fg_override,
        inline_math,
        inline_image,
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
        if let Some(ref img) = seg.inline_image {
            seg.w = img.w;
            seg.stops = vec![(seg.byte_start, seg.x), (seg.byte_end, seg.x + img.w)];
            pen_x = seg.x + seg.w + pad;
            continue;
        }
        if let Some(ref eq) = seg.inline_math {
            seg.w = eq.w;
            seg.stops = vec![(seg.byte_start, seg.x), (seg.byte_end, seg.x + eq.w)];
            pen_x = seg.x + seg.w + pad;
            continue;
        }
        let chars: Vec<char> = seg.text.chars().collect();
        if chars.is_empty() {
            seg.w = 0.0;
            seg.stops = vec![(seg.byte_start, seg.x)];
            pen_x = seg.x + pad;
            continue;
        }
        let advs = frame.advances(seg.font, &chars);
        if seg.marks.inline.as_ref().and_then(Inline::equation).is_some() {
            let acc: f32 = advs.into_iter().sum();
            seg.w = acc;
            seg.stops = vec![(seg.byte_start, seg.x), (seg.byte_end, seg.x + acc)];
            pen_x = seg.x + seg.w + pad;
            continue;
        }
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

fn palette_slot_color(slot: u8, dark: bool) -> Color {
    let hex = match slot % 10 {
        0 => 0xEF4444, // red
        1 => 0xF59E0B, // amber
        2 => 0x10B981, // emerald
        3 => 0x8B5CF6, // violet
        4 => 0x3B82F6, // blue
        5 => 0xEC4899, // pink
        6 => 0x14B8A6, // teal
        7 => 0x6366F1, // indigo
        8 => 0xF97316, // orange
        _ => 0x64748B, // slate
    };
    let c = Color::hex(hex);
    if dark {
        c.mix(Color::hex(0xE2E8F0), 0.18)
    } else {
        c
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_inline_db_card(
    frame: &mut Frame<'_>,
    clip: Rect,
    ox: f32,
    oy: f32,
    theme: &Theme,
    dark: bool,
    dr: &Rect,
    title: &str,
    view_tabs: &[(Rect, String, bool)],
    add_row_rect: Rect,
    inspector_rect: Rect,
    body: &DrawDecorDbBody,
    pointer_local: Option<(f32, f32)>,
) {
    let r = Rect::new(ox + dr.x, oy + dr.y, dr.w, dr.h);
    let card_bg = if dark {
        Color::hex(0x161B26)
    } else {
        Color::hex(0xFAFBFD)
    };
    frame.rounded(r, 8.0, card_bg);
    frame.stroke_rounded(r, 8.0, StrokeStyle::new(1.0), theme.border_strong, clip);

    // 顶栏分割线与标题
    frame.rect(
        Rect::new(r.x, r.y + 38.0, r.w, 1.0),
        theme.border,
    );
    let t_font = Font::ui(12.5).weight(FontWeight::SEMIBOLD);
    let t_m = frame.metrics(t_font);
    let t_base = r.y + (38.0 - t_m.ascent - t_m.descent) * 0.5 + t_m.ascent;
    frame.text_line(
        t_font,
        (r.x + 10.0, t_base),
        &format!("⊞ {title}"),
        TextDirection::Ltr,
        theme.foreground,
        clip,
    );

    // 视图切换页签
    let tab_font = Font::ui(11.5).weight(FontWeight::MEDIUM);
    let tab_m = frame.metrics(tab_font);
    for (vr, vname, active) in view_tabs {
        let tr = Rect::new(ox + vr.x, oy + vr.y, vr.w, vr.h);
        if *active {
            frame.rounded(tr, 5.0, theme.accent.alpha(if dark { 0.28 } else { 0.14 }));
        } else if pointer_local.is_some_and(|(px, py)| vr.contains(px, py)) {
            frame.rounded(tr, 5.0, theme.muted);
        }
        let fg = if *active {
            theme.accent
        } else {
            theme.muted_foreground
        };
        let tw = frame.measure_line(tab_font, vname, TextDirection::Ltr);
        let base = tr.y + (tr.h - tab_m.ascent - tab_m.descent) * 0.5 + tab_m.ascent;
        frame.text_line(
            tab_font,
            (tr.x + (tr.w - tw) * 0.5, base),
            vname,
            TextDirection::Ltr,
            fg,
            clip,
        );
    }

    // "+ 新建行" 与 "列/公式" 按钮
    for (br, label, primary) in [
        (add_row_rect, "+ 新建行", true),
        (inspector_rect, "列/公式", false),
    ] {
        let rr = Rect::new(ox + br.x, oy + br.y, br.w, br.h);
        let hovered = pointer_local.is_some_and(|(px, py)| br.contains(px, py));
        let bg = if primary {
            if hovered {
                theme.accent.alpha(0.24)
            } else {
                theme.accent.alpha(if dark { 0.20 } else { 0.11 })
            }
        } else if hovered {
            theme.muted
        } else {
            theme.surface
        };
        frame.rounded(rr, 5.0, bg);
        frame.stroke_rounded(
            rr,
            5.0,
            StrokeStyle::new(1.0),
            if primary {
                theme.accent.alpha(0.45)
            } else {
                theme.border
            },
            clip,
        );
        let lw = frame.measure_line(tab_font, label, TextDirection::Ltr);
        let base = rr.y + (rr.h - tab_m.ascent - tab_m.descent) * 0.5 + tab_m.ascent;
        frame.text_line(
            tab_font,
            (rr.x + (rr.w - lw) * 0.5, base),
            label,
            TextDirection::Ltr,
            if primary { theme.accent } else { theme.foreground },
            clip,
        );
    }

    match body {
        DrawDecorDbBody::Grid {
            headers,
            rows,
            stats,
        } => {
            let hdr_font = Font::ui(11.5).weight(FontWeight::SEMIBOLD);
            let hdr_m = frame.metrics(hdr_font);
            let hdr_bg = if dark {
                Color::hex(0x1F2635)
            } else {
                Color::hex(0xF1F4F9)
            };
            for h in headers {
                let hr = Rect::new(ox + h.rect.x, oy + h.rect.y, h.rect.w, h.rect.h);
                frame.rect(hr, hdr_bg);
                frame.stroke_rounded(hr, 0.0, StrokeStyle::new(1.0), theme.border, clip);
                let label = match h.kind {
                    DbCellDrawKind::Header { sort_label } => format!("{}{sort_label}", h.text),
                    _ => h.text.clone(),
                };
                let base = hr.y + (hr.h - hdr_m.ascent - hdr_m.descent) * 0.5 + hdr_m.ascent;
                frame.text_line(
                    hdr_font,
                    (hr.x + 6.0, base),
                    &label,
                    TextDirection::Ltr,
                    theme.muted_foreground,
                    hr,
                );
            }

            let cell_font = Font::ui(12.0);
            let cell_m = frame.metrics(cell_font);
            for (ri, row) in rows.iter().enumerate() {
                let row_bg = if ri % 2 == 1 {
                    theme.muted.alpha(if dark { 0.22 } else { 0.30 })
                } else {
                    theme.surface
                };
                for c in row {
                    let cr = Rect::new(ox + c.rect.x, oy + c.rect.y, c.rect.w, c.rect.h);
                    let hovered = pointer_local.is_some_and(|(px, py)| c.rect.contains(px, py));
                    frame.rect(
                        cr,
                        if hovered {
                            theme.accent.alpha(if dark { 0.14 } else { 0.06 })
                        } else {
                            row_bg
                        },
                    );
                    frame.stroke_rounded(cr, 0.0, StrokeStyle::new(1.0), theme.border, clip);
                    match c.kind {
                        DbCellDrawKind::Checkbox { checked } => {
                            let sz = 14.0;
                            let bx = Rect::new(
                                cr.x + (cr.w - sz) * 0.5,
                                cr.y + (cr.h - sz) * 0.5,
                                sz,
                                sz,
                            );
                            if checked {
                                frame.rounded(bx, 3.0, theme.accent);
                                let strokes = [
                                    Stroke::Line(bx.x + 3.0, bx.y + 7.2, bx.x + 6.0, bx.y + 10.2),
                                    Stroke::Line(bx.x + 6.0, bx.y + 10.2, bx.x + 11.0, bx.y + 4.0),
                                ];
                                frame.stroke(&strokes, 1.6, theme.accent_foreground, clip);
                            } else {
                                frame.rounded(bx, 3.0, theme.surface);
                                frame.stroke_rounded(
                                    bx,
                                    3.0,
                                    StrokeStyle::new(1.2),
                                    theme.border_strong,
                                    clip,
                                );
                            }
                        }
                        DbCellDrawKind::Pill { color_slot } => {
                            let col = palette_slot_color(color_slot, dark);
                            let pf = Font::ui(11.0).weight(FontWeight::MEDIUM);
                            let pm = frame.metrics(pf);
                            let pw = (frame.measure_line(pf, &c.text, TextDirection::Ltr) + 12.0)
                                .min((cr.w - 8.0).max(20.0));
                            let pr = Rect::new(cr.x + 5.0, cr.y + (cr.h - 20.0) * 0.5, pw, 20.0);
                            frame.rounded(pr, 10.0, col.alpha(if dark { 0.25 } else { 0.14 }));
                            let pb = pr.y + (pr.h - pm.ascent - pm.descent) * 0.5 + pm.ascent;
                            frame.text_line(pf, (pr.x + 6.0, pb), &c.text, TextDirection::Ltr, col, pr);
                        }
                        DbCellDrawKind::Progress { ratio } => {
                            let bar_w = (cr.w - 42.0).max(16.0);
                            let track = Rect::new(cr.x + 6.0, cr.y + (cr.h - 6.0) * 0.5, bar_w, 6.0);
                            frame.rounded(track, 3.0, theme.muted);
                            if ratio > 0.01 {
                                frame.rounded(
                                    Rect::new(track.x, track.y, (track.w * ratio).max(4.0), 6.0),
                                    3.0,
                                    if ratio >= 1.0 {
                                        Color::hex(0x10B981)
                                    } else {
                                        theme.accent
                                    },
                                );
                            }
                            let pf = Font::mono(10.5);
                            let pm = frame.metrics(pf);
                            let pb = cr.y + (cr.h - pm.ascent - pm.descent) * 0.5 + pm.ascent;
                            frame.text_line(
                                pf,
                                (track.right() + 4.0, pb),
                                &c.text,
                                TextDirection::Ltr,
                                theme.muted_foreground,
                                cr,
                            );
                        }
                        DbCellDrawKind::Text { muted, is_formula } => {
                            let fg = if is_formula {
                                Color::hex(if dark { 0xA5B4FC } else { 0x4338CA })
                            } else if muted {
                                theme.muted_foreground
                            } else {
                                theme.foreground
                            };
                            let f = if is_formula { Font::mono(11.5) } else { cell_font };
                            let m = if is_formula { frame.metrics(f) } else { cell_m };
                            let base = cr.y + (cr.h - m.ascent - m.descent) * 0.5 + m.ascent;
                            frame.text_line(f, (cr.x + 6.0, base), &c.text, TextDirection::Ltr, fg, cr);
                        }
                        _ => {}
                    }
                }
            }

            let st_font = Font::mono(11.0).weight(FontWeight::MEDIUM);
            let st_m = frame.metrics(st_font);
            for s in stats {
                let sr = Rect::new(ox + s.rect.x, oy + s.rect.y, s.rect.w, s.rect.h);
                frame.rect(sr, hdr_bg.alpha(0.75));
                frame.stroke_rounded(sr, 0.0, StrokeStyle::new(1.0), theme.border, clip);
                if !s.text.is_empty() {
                    let base = sr.y + (sr.h - st_m.ascent - st_m.descent) * 0.5 + st_m.ascent;
                    frame.text_line(
                        st_font,
                        (sr.x + 6.0, base),
                        &s.text,
                        TextDirection::Ltr,
                        theme.accent,
                        sr,
                    );
                }
            }
        }
        DrawDecorDbBody::Kanban { cols } => {
            let lane_bg = if dark {
                Color::hex(0x1E2534)
            } else {
                Color::hex(0xF1F4F9)
            };
            let hdr_font = Font::ui(11.5).weight(FontWeight::SEMIBOLD);
            let hdr_m = frame.metrics(hdr_font);
            let title_font = Font::ui(12.5).weight(FontWeight::MEDIUM);
            let title_m = frame.metrics(title_font);
            let meta_font = Font::mono(10.5);
            let meta_m = frame.metrics(meta_font);

            for col in cols {
                let cr = Rect::new(ox + col.col_rect.x, oy + col.col_rect.y, col.col_rect.w, col.col_rect.h);
                frame.rounded(cr, 6.0, lane_bg);
                let hr = Rect::new(ox + col.header_rect.x, oy + col.header_rect.y, col.header_rect.w, col.header_rect.h);
                let hlabel = format!("{} ({})", col.title, col.count);
                let hb = hr.y + (hr.h - hdr_m.ascent - hdr_m.descent) * 0.5 + hdr_m.ascent;
                frame.text_line(hdr_font, (hr.x + 8.0, hb), &hlabel, TextDirection::Ltr, theme.muted_foreground, hr);

                for card in &col.cards {
                    let kr = Rect::new(ox + card.rect.x, oy + card.rect.y, card.rect.w, card.rect.h);
                    frame.rounded(kr, 6.0, theme.surface);
                    frame.stroke_rounded(kr, 6.0, StrokeStyle::new(1.0), theme.border, clip);
                    frame.text_line(
                        title_font,
                        (kr.x + 8.0, kr.y + 8.0 + title_m.ascent),
                        &card.title,
                        TextDirection::Ltr,
                        theme.foreground,
                        Rect::new(kr.x, kr.y, (kr.w - 28.0).max(20.0), kr.h),
                    );
                    if !card.meta.is_empty() {
                        frame.text_line(
                            meta_font,
                            (kr.x + 8.0, kr.y + kr.h - 10.0 - meta_m.descent + meta_m.ascent * 0.5),
                            &card.meta,
                            TextDirection::Ltr,
                            theme.muted_foreground,
                            kr,
                        );
                    }
                    let ar = Rect::new(ox + card.advance_rect.x, oy + card.advance_rect.y, card.advance_rect.w, card.advance_rect.h);
                    let ahov = pointer_local.is_some_and(|(px, py)| card.advance_rect.contains(px, py));
                    frame.rounded(ar, 4.0, if ahov { theme.accent.alpha(0.24) } else { theme.muted });
                    frame.text_line(
                        Font::ui(11.0).weight(FontWeight::BOLD),
                        (ar.x + 4.0, ar.y + 13.0),
                        "→",
                        TextDirection::Ltr,
                        theme.accent,
                        ar,
                    );
                }
            }
        }
    }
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

#[cfg(test)]
mod perf_tests {
    use super::*;

    #[test]
    fn image_cache_enforces_byte_budget_and_wikilink_cache_filters_fast() {
        let mut cache = ImageCache::default();
        let chunk_bytes = 50 * 1024 * 1024;
        cache.insert_rgba("a.png", 1024, 1024, vec![1u8; chunk_bytes]);
        cache.insert_rgba("b.png", 1024, 1024, vec![2u8; chunk_bytes]);
        assert_eq!(cache.entries.len(), 2);
        assert_eq!(cache.total_bytes, chunk_bytes * 2);

        // 插入第 3 张 50 MiB 图片将超 128 MiB 预算，必须 LRU 淘汰最旧的 a.png
        cache.insert_rgba("c.png", 1024, 1024, vec![3u8; chunk_bytes]);
        assert!(!cache.entries.contains_key("a.png"));
        assert!(cache.entries.contains_key("b.png"));
        assert!(cache.entries.contains_key("c.png"));
        assert!(cache.total_bytes <= MAX_IMG_CACHE_BYTES);

        cache.clear_all();
        assert_eq!(cache.total_bytes, 0);
        assert_eq!(cache.ready_count(), 0);

        let mut canvas = NoteCanvasState::new_from_note(
            None,
            "空",
            "",
            kejian_core::NoteFormat::Markdown,
        );
        let shared: Arc<Vec<(kejian_core::Id, String, String)>> = Arc::new(
            (0..15_000usize)
                .map(|i| {
                    let t = if i == 14_500 {
                        "刻简架构手册".to_string()
                    } else {
                        format!("第 {i} 卷笔记")
                    };
                    let low = t.to_lowercase();
                    (uuid::Uuid::from_u128(0x5000_0000 + i as u128), t, low)
                })
                .collect(),
        );
        canvas.set_wikilink_candidates_shared(7, shared);
        let first = canvas.filtered_wikilink_items("刻简架构");
        assert_eq!(first.len(), 2); // 1 命中 + 1 新建兜底
        assert_eq!(first[0].0, "刻简架构手册");
        let second = canvas.filtered_wikilink_items("刻简架构");
        assert_eq!(second, first);
        let exact = canvas.filtered_wikilink_items("刻简架构手册");
        assert_eq!(exact.len(), 1);
        assert!(!exact[0].2);

        // 多词中文 + 拼音 + 中拼混搜
        canvas.set_wikilink_candidates(vec![
            (uuid::Uuid::from_u128(1), "高级系统架构手册".into()),
            (uuid::Uuid::from_u128(2), "草履虫分流配置教程".into()),
        ]);
        let multi = canvas.filtered_wikilink_items("系统 架构");
        assert!(multi.iter().any(|it| it.0 == "高级系统架构手册" && !it.2));
        let py = canvas.filtered_wikilink_items("clc");
        assert!(py.iter().any(|it| it.0 == "草履虫分流配置教程" && !it.2));
        let mixed = canvas.filtered_wikilink_items("clc 分流");
        assert!(mixed.iter().any(|it| it.0 == "草履虫分流配置教程" && !it.2));
    }

    #[test]
    fn paint_rev_never_collides_across_loading_images_and_note_switches() {
        let id_a = uuid::Uuid::from_u128(0xaaaa);
        let id_b = uuid::Uuid::from_u128(0xbbbb);
        let mut canvas = NoteCanvasState::new_from_note(
            Some(id_a),
            "教程",
            "正在加载笔记内容…",
            kejian_core::NoteFormat::Markdown,
        );
        canvas.read_only = true;
        let rev_loading = canvas.paint_rev(false);

        // 1. 同 note_id、同 session.revision()=0、同 read_only=true，加载为真正文必须改变 paint_rev
        canvas.sync_from_note(
            Some(id_a),
            "教程",
            "# 正文标题\n\n真实内容段落",
            kejian_core::NoteFormat::Markdown,
        );
        let rev_loaded = canvas.paint_rev(false);
        assert_ne!(rev_loading, rev_loaded, "loading -> loaded must change paint_rev");

        // 2. 连续两次图片解码完成（即便中间 layout_dirty 被 paint 清除）必须每次都改变 paint_rev
        canvas.layout_dirty = false;
        canvas.apply_decoded_image(
            "/storage/local/org/notes/a.png".into(),
            Some((1, 1, vec![255, 255, 255, 255])),
        );
        let rev_img1 = canvas.paint_rev(false);
        assert_ne!(rev_loaded, rev_img1, "first decoded image must change paint_rev");

        canvas.layout_dirty = false;
        canvas.apply_decoded_image(
            "/storage/local/org/notes/b.png".into(),
            Some((1, 1, vec![0, 0, 0, 255])),
        );
        let rev_img2 = canvas.paint_rev(false);
        assert_ne!(rev_img1, rev_img2, "second decoded image must change paint_rev");

        // 3. 在两篇不同笔记之间切换必须改变 paint_rev
        canvas.sync_from_note(
            Some(id_b),
            "另一篇",
            "# 另一篇内容",
            kejian_core::NoteFormat::Markdown,
        );
        let rev_b = canvas.paint_rev(false);
        assert_ne!(rev_img2, rev_b, "switching note must change paint_rev");
    }

    #[test]
    fn decode_image_bytes_decodes_webp_and_rejects_bad_inputs() {
        use image::ImageEncoder;

        // 无 Alpha WebP (RGB8)
        let mut rgb = Vec::with_capacity(8 * 6 * 3);
        for _ in 0..8 * 6 {
            rgb.extend_from_slice(&[20, 140, 220]);
        }
        let mut webp_rgb = Vec::new();
        image::codecs::webp::WebPEncoder::new_lossless(&mut webp_rgb)
            .write_image(&rgb, 8, 6, image::ExtendedColorType::Rgb8)
            .expect("encode lossless rgb webp");
        let dec_rgb = decode_image_bytes(&webp_rgb, None).expect("decode rgb webp");
        assert_eq!((dec_rgb.width, dec_rgb.height), (8, 6));
        assert_eq!(&dec_rgb.rgba[0..4], &[20, 140, 220, 255]);

        // 含 Alpha WebP (RGBA8)
        let mut rgba = Vec::with_capacity(4 * 4 * 4);
        for _ in 0..4 * 4 {
            rgba.extend_from_slice(&[230, 80, 40, 180]);
        }
        let mut webp_rgba = Vec::new();
        image::codecs::webp::WebPEncoder::new_lossless(&mut webp_rgba)
            .write_image(&rgba, 4, 4, image::ExtendedColorType::Rgba8)
            .expect("encode lossless rgba webp");
        let dec_rgba = decode_image_bytes(&webp_rgba, Some("webp")).expect("decode rgba webp");
        assert_eq!((dec_rgba.width, dec_rgba.height), (4, 4));
        assert_eq!(&dec_rgba.rgba[0..4], &[230, 80, 40, 180]);

        // 空字节与坏头必须返回 Err
        assert!(decode_image_bytes(b"", Some("webp")).is_err());
        assert!(decode_image_bytes(b"RIFF\x00\x00\x00\x00WEBPBAD!", Some("webp")).is_err());
    }

    #[test]
    fn image_cache_keeps_pending_and_protected_entries_beyond_old_limit() {
        let mut cache = ImageCache::default();
        let mut protected = HashSet::new();
        let mut pending = Vec::new();
        for i in 0..80 {
            let url = format!("/storage/local/org/notes/img-{i}.webp");
            protected.insert(url.clone());
            assert_eq!(cache.get_dims_or_queue(&url, false, &mut pending, &protected), None);
        }
        assert_eq!(pending.len(), 80);
        for i in 0..80 {
            let url = format!("/storage/local/org/notes/img-{i}.webp");
            assert!(cache.is_pending(&url), "pending entry {url} must not be evicted");
        }
        // 解码前 40 张，其余 40 张 Pending 仍必须保持 Pending
        for i in 0..40 {
            let url = format!("/storage/local/org/notes/img-{i}.webp");
            cache.apply_decoded(url, Some((16, 16, vec![9u8; 16 * 16 * 4])), &protected);
        }
        assert_eq!(cache.ready_count(), 40);
        for i in 40..80 {
            let url = format!("/storage/local/org/notes/img-{i}.webp");
            assert!(cache.is_pending(&url));
        }
        // 清理未发送的 Pending 不应影响 Ready 条目
        let unsent = "/storage/local/org/notes/img-79.webp";
        cache.remove_if_pending(unsent);
        assert!(!cache.is_pending(unsent));
        assert_eq!(cache.ready_count(), 40);
    }
}
