use crate::{
    app::{self, App},
    model::Location,
};
use std::path::{Path, PathBuf};
use windows_sys::Win32::UI::Controls::{
    BeginBufferedPaint, BufferedPaintInit, BufferedPaintUnInit, EndBufferedPaint,
    BPBF_COMPATIBLEBITMAP,
};
use windows_sys::Win32::{Foundation::*, Graphics::Gdi::*};

pub const TOOLBAR_HEIGHT: i32 = 46;
pub const ADDRESS_OFFSET: i32 = 42;
pub const GUTTER: i32 = 10;
const SETTINGS_FOOTER: i32 = 46;

pub(crate) struct ToolbarLayout {
    pub search: (i32, i32),
    pub undo_x: i32,
    segment_x: i32,
    segment_width: i32,
    caption_x: i32,
}

impl ToolbarLayout {
    pub fn new(width: i32, sidebar: i32, bottom: bool) -> Self {
        // The system title bar and the bottom window buttons have different bounds.
        let caption_x = width
            - if bottom {
                3 * crate::frame::BUTTON_WIDTH
            } else {
                168
            };
        let segment_width = if width >= 1000 { 60 } else { 36 };
        let segment_x = caption_x - 16 - 3 * segment_width;
        let undo_x = segment_x - 48;
        let search_x = if sidebar > 0 {
            sidebar + 6
        } else if width >= 1000 {
            140
        } else {
            100
        };
        Self {
            search: (search_x, (undo_x - 20).min(search_x + 480)),
            undo_x,
            segment_x,
            segment_width,
            caption_x,
        }
    }
}

/// The same unmodified tab strip supplies click bounds and drag midpoints.
#[derive(Clone, Copy)]
pub(crate) struct TabStrip {
    pub first: usize,
    pub visible: usize,
    pub width: i32,
    pub left: i32,
    overflow: bool,
}

impl TabStrip {
    pub fn new(l: i32, r: i32, count: usize, selected: usize, preferred_first: usize) -> Self {
        let space = r - l;
        const MIN_WIDTH: i32 = 82;
        let overflow = count > ((space - 38) / MIN_WIDTH).max(1) as usize;
        let available = space - if overflow { 64 } else { 35 } - 3;
        let visible = count.min(((available + 3) / MIN_WIDTH).max(1) as usize);
        Self {
            first: preferred_first
                .min(selected)
                .max((selected + 1).saturating_sub(visible))
                .min(count.saturating_sub(visible)),
            visible,
            width: (available / visible.max(1) as i32).clamp(1, 146),
            left: l + 3,
            overflow,
        }
    }

    pub fn insertion(&self, x: i32) -> usize {
        let after_midpoint = (x - self.left + self.width / 2).max(0) / self.width;
        self.first + (after_midpoint as usize).min(self.visible)
    }
}
#[derive(Clone, PartialEq, Eq)]
pub enum Action {
    Count(usize),
    Search,
    GlobalSearch,
    Sidebar,
    Settings,
    Undo,
    Page(usize, bool),
    ClearLocal(usize),
    Place(usize),
    Favorite(PathBuf),
    SidebarScroll(bool),
    Path(usize, PathBuf),
    Focus(usize),
    Address(usize),
    Refresh(usize),
    Back(usize),
    Forward(usize),
    Up(usize),
    Tab(usize, usize),
    New(usize),
    Close(usize, usize),
    TabMenu(usize),
    Ancestors(usize),
}
#[derive(PartialEq, Eq)]
pub struct Region {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub action: Action,
}
impl Region {
    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
}

const SIDE_STEP: i32 = 37;
pub struct SidebarLayout {
    quick: i32,
    favorites: i32,
    drives: i32,
    bottom: i32,
    pub max_scroll: i32,
}

impl SidebarLayout {
    pub fn new(app: &App) -> Self {
        let slim = app.sidebar() < 100;
        let group = if slim { 17 } else { 41 };
        let quick = app.panes_top() + 12 + if slim { 0 } else { 26 };
        let quick_count = app.places.partition_point(|p| !p.drive);
        let drive_count = app.places.len() - quick_count;
        let favorites = quick + quick_count as i32 * SIDE_STEP + group;
        let fav_height = if app.favorites.paths.is_empty() {
            if slim {
                0
            } else {
                24
            }
        } else {
            app.favorites.paths.len() as i32 * SIDE_STEP
        };
        let drives = favorites + fav_height + if drive_count == 0 { 0 } else { group };
        let end = drives + drive_count as i32 * SIDE_STEP + 6;
        let settings = app.panes_bottom() - SETTINGS_FOOTER;
        let bottom = if end > settings {
            settings - 27
        } else {
            settings
        };
        Self {
            quick,
            favorites,
            drives,
            bottom,
            max_scroll: (end - bottom).max(0),
        }
    }
}
const fn color(r: u32, g: u32, b: u32) -> u32 {
    r | (g << 8) | (b << 16)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum ColorStyle {
    Celadon = 0,
    Indigo = 1,
    Plum = 2,
    Forest = 3,
    Amber = 4,
    Rose = 5,
    Graphite = 6,
}
pub(crate) const STYLE_COUNT: usize = 7;
pub(crate) const STYLES: [ColorStyle; STYLE_COUNT] = [
    ColorStyle::Celadon,
    ColorStyle::Indigo,
    ColorStyle::Plum,
    ColorStyle::Forest,
    ColorStyle::Amber,
    ColorStyle::Rose,
    ColorStyle::Graphite,
];
impl ColorStyle {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Celadon => "青瓷",
            Self::Indigo => "黛蓝",
            Self::Plum => "绛紫",
            Self::Forest => "松绿",
            Self::Amber => "琥珀",
            Self::Rose => "玫瑰",
            Self::Graphite => "石墨",
        }
    }
    pub(crate) fn from_index(index: u8) -> Self {
        STYLES.get(index as usize).copied().unwrap_or(Self::Celadon)
    }
}

// Each style pairs its accent (selection, controls) with a muted complementary
// ember for the recency highlight. The ember is deliberately a different hue from
// the accent so recent rows never read as selected rows, and every style gets its
// own ember so the highlight visibly tracks the chosen color style.
const ACCENT: [[u32; 2]; STYLE_COUNT] = [
    [color(13, 115, 107), color(94, 234, 212)],
    [color(67, 86, 190), color(140, 160, 255)],
    [color(140, 70, 150), color(214, 150, 225)],
    [color(40, 120, 70), color(120, 210, 140)],
    [color(190, 120, 30), color(240, 180, 90)],
    [color(190, 70, 110), color(240, 140, 175)],
    [color(70, 86, 98), color(170, 190, 205)],
];
const TINT: [[u32; 2]; STYLE_COUNT] = [
    [color(205, 235, 230), color(22, 66, 62)],
    [color(214, 221, 247), color(38, 46, 86)],
    [color(235, 216, 240), color(66, 40, 72)],
    [color(210, 235, 215), color(30, 64, 42)],
    [color(247, 228, 196), color(78, 58, 28)],
    [color(247, 216, 228), color(78, 38, 54)],
    [color(222, 228, 233), color(52, 62, 70)],
];
const EMBER: [[u32; 2]; STYLE_COUNT] = [
    [color(206, 112, 116), color(224, 132, 136)],
    [color(214, 164, 96), color(228, 180, 110)],
    [color(150, 176, 110), color(170, 196, 130)],
    [color(200, 120, 164), color(220, 140, 184)],
    [color(120, 156, 204), color(140, 176, 224)],
    [color(110, 172, 164), color(130, 192, 184)],
    [color(156, 140, 190), color(176, 160, 210)],
];
const SURFACE: [u32; 2] = [0xffffff, color(32, 39, 44)];

static STYLE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
pub(crate) fn style() -> ColorStyle {
    ColorStyle::from_index(STYLE.load(std::sync::atomic::Ordering::Relaxed))
}
pub(crate) fn set_style(style: ColorStyle) {
    STYLE.store(style as u8, std::sync::atomic::Ordering::Relaxed);
}

const fn channel(base: u32, ember: u32, shift: u32, num: u32, den: u32) -> u32 {
    let b = ((base >> shift) & 255) as i32;
    let e = ((ember >> shift) & 255) as i32;
    let v = b + (e - b) * num as i32 / den as i32;
    let v = if v < 0 {
        0
    } else if v > 255 {
        255
    } else {
        v
    };
    (v as u32) << shift
}
const fn blend(base: u32, ember: u32, num: u32, den: u32) -> u32 {
    channel(base, ember, 0, num, den)
        | channel(base, ember, 8, num, den)
        | channel(base, ember, 16, num, den)
}
const RECENCY_RAMP: [u32; 6] = [0, 12, 20, 28, 38, 50];
const fn build_recency() -> [[[u32; 6]; 2]; STYLE_COUNT] {
    let mut table = [[[0u32; 6]; 2]; STYLE_COUNT];
    let mut s = 0;
    while s < STYLE_COUNT {
        let mut d = 0;
        while d < 2 {
            let mut l = 0;
            while l < 6 {
                table[s][d][l] = if l == 0 {
                    SURFACE[d]
                } else {
                    blend(SURFACE[d], EMBER[s][d], RECENCY_RAMP[l], 100)
                };
                l += 1;
            }
            d += 1;
        }
        s += 1;
    }
    table
}
const RECENCY: [[[u32; 6]; 2]; STYLE_COUNT] = build_recency();
pub(crate) fn recency_background(style: ColorStyle, dark: bool, level: u8) -> u32 {
    RECENCY[style as usize][dark as usize][level.min(5) as usize]
}

#[derive(Clone, Copy)]
pub(crate) struct Palette {
    frame: u32,
    pub(crate) border: u32,
    pub(crate) caption: u32,
    pub(crate) surface: u32,
    pub(crate) shelf: u32,
    pub(crate) rail: u32,
    pub(crate) ink: u32,
    pub(crate) secondary: u32,
    pub(crate) ghost: u32,
    pub(crate) muted_line: u32,
    pub(crate) accent: u32,
    pub(crate) tint: u32,
}
impl Palette {
    const LIGHT: Self = Self {
        frame: color(234, 239, 241),
        border: color(154, 170, 175),
        caption: color(249, 251, 252),
        surface: 0xffffff,
        shelf: color(240, 244, 245),
        rail: color(245, 248, 249),
        ink: color(30, 43, 49),
        secondary: color(73, 91, 98),
        ghost: color(94, 111, 118),
        muted_line: color(214, 223, 226),
        accent: ACCENT[0][0],
        tint: TINT[0][0],
    };
    const DARK: Self = Self {
        frame: color(21, 26, 30),
        border: color(84, 101, 109),
        caption: color(29, 36, 40),
        surface: color(32, 39, 44),
        shelf: color(40, 48, 54),
        rail: color(27, 34, 39),
        ink: color(231, 238, 241),
        secondary: color(183, 199, 205),
        ghost: color(153, 171, 177),
        muted_line: color(53, 66, 73),
        accent: ACCENT[0][1],
        tint: TINT[0][1],
    };
    pub(crate) fn styled(dark: bool, style: ColorStyle) -> Self {
        let mut palette = if dark { Self::DARK } else { Self::LIGHT };
        palette.accent = ACCENT[style as usize][dark as usize];
        palette.tint = TINT[style as usize][dark as usize];
        palette
    }
    pub(crate) fn new(dark: bool) -> Self {
        Self::styled(dark, style())
    }
}
pub(crate) fn caption_button_colors(
    dark: bool,
    hot: bool,
    pressed: bool,
    close: bool,
) -> (u32, u32) {
    let c = Palette::new(dark);
    if close && (hot || pressed) {
        (
            0xffffff,
            if pressed {
                color(181, 16, 35)
            } else {
                color(196, 43, 28)
            },
        )
    } else {
        (
            c.ink,
            if pressed {
                c.border
            } else if hot {
                c.muted_line
            } else {
                c.caption
            },
        )
    }
}

pub fn input_background(dark: bool) -> u32 {
    Palette::new(dark).surface
}
pub fn text_color(dark: bool) -> u32 {
    Palette::new(dark).ink
}

pub struct Fonts {
    pub body: HFONT,
    pub(crate) small: HFONT,
    pub(crate) strong: HFONT,
    pub(crate) icon: HFONT,
}
impl Fonts {
    pub unsafe fn new(dpi: u32) -> Self {
        let f = |name: &str, size: i32, weight: i32| {
            CreateFontW(
                -(size * dpi as i32 + 48) / 96,
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                1,
                0,
                0,
                5,
                0,
                app::wide(name).as_ptr(),
            )
        };
        Self {
            body: f("Microsoft YaHei UI", 14, 400),
            small: f("Microsoft YaHei UI", 12, 400),
            strong: f("Microsoft YaHei UI", 14, 600),
            icon: f("Segoe MDL2 Assets", 15, 400),
        }
    }
}
impl Drop for Fonts {
    fn drop(&mut self) {
        unsafe {
            for f in [self.body, self.small, self.strong, self.icon] {
                DeleteObject(f);
            }
        }
    }
}

struct Canvas<'a> {
    a: &'a App,
    dc: HDC,
    regions: Vec<Region>,
    colors: Palette,
    dirty: RECT,
}
impl Canvas<'_> {
    fn visible(&self, rect: &RECT) -> bool {
        rect.right > self.dirty.left
            && rect.left < self.dirty.right
            && rect.bottom > self.dirty.top
            && rect.top < self.dirty.bottom
    }
    fn rect(&self, x: i32, y: i32, w: i32, h: i32) -> RECT {
        RECT {
            left: self.a.px(x),
            top: self.a.px(y),
            right: self.a.px(x + w),
            bottom: self.a.px(y + h),
        }
    }
    unsafe fn fill(&self, x: i32, y: i32, w: i32, h: i32, c: u32) {
        let rect = self.rect(x, y, w, h);
        if !self.visible(&rect) {
            return;
        }
        SetDCBrushColor(self.dc, c);
        FillRect(self.dc, &rect, GetStockObject(DC_BRUSH));
    }
    unsafe fn round(&self, x: i32, y: i32, w: i32, h: i32, r: i32, c: u32) {
        let q = self.rect(x, y, w, h);
        if !self.visible(&q) {
            return;
        }
        SetDCBrushColor(self.dc, c);
        RoundRect(
            self.dc,
            q.left,
            q.top,
            q.right,
            q.bottom,
            self.a.px(r * 2),
            self.a.px(r * 2),
        );
    }
    unsafe fn label(
        &self,
        s: &str,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        font: HFONT,
        c: u32,
        flags: u32,
    ) {
        let mut r = self.rect(x, y, w, h);
        if w <= 0 || s.is_empty() || !self.visible(&r) {
            return;
        }
        SelectObject(self.dc, font);
        SetTextColor(self.dc, c);
        let text = app::wide(s);
        DrawTextW(
            self.dc,
            text.as_ptr(),
            (text.len() - 1) as i32,
            &mut r,
            DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | flags,
        );
    }
    unsafe fn glyph(&self, c: char, x: i32, y: i32, w: i32, h: i32, col: u32) {
        self.label(
            &c.to_string(),
            x,
            y,
            w,
            h,
            self.a.fonts.icon,
            col,
            DT_CENTER,
        );
    }
    unsafe fn measure(&self, s: &str, font: HFONT) -> i32 {
        SelectObject(self.dc, font);
        let s = app::wide(s);
        let mut size = SIZE::default();
        GetTextExtentPoint32W(self.dc, s.as_ptr(), (s.len() - 1) as _, &mut size);
        self.a.logical(size.cx) + 2
    }
    fn hit(&mut self, x: i32, y: i32, w: i32, h: i32, action: Action) {
        if w > 0 && h > 0 {
            self.regions.push(Region { x, y, w, h, action });
        }
    }
    fn hovered(&self, action: &Action) -> bool {
        self.a.hover.as_ref() == Some(action)
    }
    fn accepts_file_drop(&self, action: &Action) -> bool {
        self.a.file_drop_target.as_ref() == Some(action)
    }
    unsafe fn drop_highlight(&self, x: i32, y: i32, w: i32, h: i32, radius: i32) {
        if w > 2 && h > 2 {
            self.round(x, y, w, h, radius, self.colors.accent);
            self.round(x + 1, y + 1, w - 2, h - 2, radius - 1, self.colors.tint);
        }
    }
    unsafe fn icon_button(
        &mut self,
        icon: char,
        x: i32,
        y: i32,
        size: i32,
        action: Action,
        enabled: bool,
    ) {
        self.draw_button(icon, x, y, size, &action, enabled);
        if enabled {
            self.hit(x, y, size, size, action);
        }
    }
    unsafe fn draw_button(
        &self,
        icon: char,
        x: i32,
        y: i32,
        size: i32,
        action: &Action,
        enabled: bool,
    ) {
        if enabled && self.hovered(action) {
            self.round(x, y, size, size, 4, self.colors.tint);
        }
        self.glyph(
            icon,
            x,
            y,
            size,
            size,
            if enabled {
                self.colors.secondary
            } else {
                self.colors.border
            },
        );
    }
    unsafe fn sidebar(&mut self) {
        let a = self.a;
        let w = a.sidebar();
        if w == 0 {
            return;
        }
        let c = self.colors;
        self.fill(
            0,
            a.panes_top(),
            w - 1,
            a.panes_bottom() - a.panes_top(),
            c.rail,
        );
        self.fill(
            w - 1,
            a.panes_top(),
            1,
            a.panes_bottom() - a.panes_top(),
            c.muted_line,
        );
        let layout = SidebarLayout::new(a);
        let offset = a.sidebar_offset.min(layout.max_scroll);
        let bottom = layout.bottom;
        let saved = SaveDC(self.dc);
        IntersectClipRect(self.dc, 0, a.px(a.panes_top()), a.px(w - 1), a.px(bottom));
        let slim = w < 100;
        let quick = layout.quick - offset;
        let fav = layout.favorites - offset;
        let drives = layout.drives - offset;
        if !slim {
            self.label(
                "快速访问",
                17,
                quick - 26,
                w - 30,
                20,
                a.fonts.small,
                c.secondary,
                0,
            );
        }
        self.sidebar_heading("喜欢列表", fav, w, slim);
        let drive_start = a.places.partition_point(|p| !p.drive);
        let visible = |top: i32, count: usize| {
            let first = ((a.panes_top() - top).max(0) / SIDE_STEP) as usize;
            let end = ((bottom - top).max(0) + SIDE_STEP - 1) / SIDE_STEP;
            first.min(count)..(end as usize).min(count)
        };
        let current = a.panes[a.active].location().directory();
        for i in visible(quick, drive_start) {
            let p = &a.places[i];
            self.side_row(
                quick + i as i32 * SIDE_STEP,
                &p.label,
                p.icon,
                Action::Place(i),
                current == Some(&p.path),
                &layout,
            );
        }
        if a.favorites.paths.is_empty() {
            if !slim {
                self.label(
                    "右键文件夹可添加",
                    17,
                    fav,
                    w - 30,
                    24,
                    a.fonts.small,
                    c.ghost,
                    0,
                );
            }
        } else {
            for i in visible(fav, a.favorites.paths.len()) {
                let path = &a.favorites.paths[i];
                let label = path
                    .file_name()
                    .unwrap_or(path.as_os_str())
                    .to_string_lossy();
                self.side_row(
                    fav + i as i32 * SIDE_STEP,
                    &label,
                    '\u{e734}',
                    Action::Favorite(path.clone()),
                    current == Some(path),
                    &layout,
                );
            }
        }
        if drive_start < a.places.len() {
            self.sidebar_heading("驱动器", drives, w, slim);
            for n in visible(drives, a.places.len() - drive_start) {
                let i = drive_start + n;
                let p = &a.places[i];
                self.side_row(
                    drives + n as i32 * SIDE_STEP,
                    &p.label,
                    p.icon,
                    Action::Place(i),
                    current == Some(&p.path),
                    &layout,
                );
            }
        }
        RestoreDC(self.dc, saved);
        if layout.max_scroll > 0 {
            self.fill(6, bottom, w - 13, 1, c.muted_line);
            self.icon_button(
                '\u{e70e}',
                w / 2 - 25,
                bottom + 2,
                23,
                Action::SidebarScroll(false),
                offset > 0,
            );
            self.icon_button(
                '\u{e70d}',
                w / 2 + 1,
                bottom + 2,
                23,
                Action::SidebarScroll(true),
                offset < layout.max_scroll,
            );
        }
        let y = a.panes_bottom() - SETTINGS_FOOTER;
        self.fill(10, y, w - 21, 1, c.muted_line);
        if self.hovered(&Action::Settings) {
            self.round(6, y + 5, w - 13, 36, 6, c.tint);
        }
        self.glyph(
            '\u{e713}',
            if slim { (w - 34) / 2 } else { 12 },
            y + 5,
            34,
            36,
            c.secondary,
        );
        if !slim {
            self.label("设置", 48, y + 5, w - 58, 36, a.fonts.body, c.ink, 0);
        }
        self.hit(6, y + 5, w - 13, 36, Action::Settings);
    }

    unsafe fn sidebar_heading(&mut self, label: &str, rows_top: i32, width: i32, slim: bool) {
        let heading = if slim { rows_top } else { rows_top - 24 };
        if slim {
            self.fill(16, heading - 9, width - 33, 1, self.colors.muted_line);
        } else {
            self.label(
                label,
                17,
                heading,
                width - 30,
                20,
                self.a.fonts.small,
                self.colors.secondary,
                0,
            );
        }
    }

    unsafe fn side_row(
        &mut self,
        y: i32,
        label: &str,
        icon: char,
        action: Action,
        active: bool,
        layout: &SidebarLayout,
    ) {
        if !(self.a.panes_top()..layout.bottom).contains(&(y + 16)) {
            return;
        }
        let w = self.a.sidebar();
        let c = self.colors;
        if self.accepts_file_drop(&action) {
            self.drop_highlight(6, y, w - 13, 33, 6);
        } else if active || self.hovered(&action) {
            self.round(6, y, w - 13, 33, 6, if active { c.tint } else { c.shelf });
        }
        if active {
            self.round(6, y + 10, 3, 13, 1, c.accent);
        }
        let slim = w < 100;
        self.glyph(
            icon,
            if slim { 11 } else { 12 },
            y,
            34,
            33,
            if active { c.accent } else { c.secondary },
        );
        if !slim {
            self.label(
                label,
                48,
                y,
                w - 58,
                33,
                if active {
                    self.a.fonts.strong
                } else {
                    self.a.fonts.body
                },
                if active { c.accent } else { c.ink },
                DT_END_ELLIPSIS,
            );
        }
        let hit_y = y.max(self.a.panes_top());
        self.hit(
            6,
            hit_y,
            w - 13,
            (y + 33).min(layout.bottom) - hit_y,
            action,
        );
    }

    unsafe fn header(&mut self) {
        let a = self.a;
        let c = self.colors;
        let y = a.toolbar_y();
        self.fill(0, y, a.width, TOOLBAR_HEIGHT, c.caption);
        let divider = if a.settings.toolbar_at_bottom {
            y
        } else {
            y + TOOLBAR_HEIGHT - 1
        };
        self.fill(0, divider, a.width, 1, c.muted_line);
        let side = a.sidebar();
        let layout = ToolbarLayout::new(a.width, side, a.settings.toolbar_at_bottom);
        let sidebar_width = if side >= 100 { 100 } else { 36 };
        let sidebar_x = if side > 0 && side < 100 {
            (side - sidebar_width) / 2
        } else {
            10
        };
        let sidebar_bg = if self.hovered(&Action::Sidebar) {
            c.tint
        } else {
            c.caption
        };
        self.round(sidebar_x, y + 7, sidebar_width, 32, 6, sidebar_bg);
        self.round(sidebar_x + 9, y + 16, 18, 14, 2, c.secondary);
        self.round(sidebar_x + 10, y + 17, 16, 12, 2, sidebar_bg);
        self.fill(
            sidebar_x + 11,
            y + 18,
            4,
            10,
            if a.settings.sidebar_visible {
                c.accent
            } else {
                c.border
            },
        );
        if side >= 100 {
            self.label(
                "收起侧栏",
                sidebar_x + 36,
                y + 7,
                62,
                32,
                a.fonts.small,
                c.secondary,
                0,
            );
        }
        self.hit(sidebar_x, y + 7, sidebar_width, 32, Action::Sidebar);
        if side == 0 {
            if a.width >= 1000 {
                if self.hovered(&Action::Settings) {
                    self.round(52, y + 7, 70, 32, 6, c.tint);
                }
                self.glyph('\u{e713}', 52, y + 7, 32, 32, c.secondary);
                self.label("设置", 83, y + 7, 36, 32, a.fonts.small, c.secondary, 0);
                self.hit(52, y + 7, 70, 32, Action::Settings);
            } else {
                self.icon_button('\u{e713}', 52, y + 7, 32, Action::Settings, true);
            }
        }

        let (left, end) = layout.search;
        self.round(left, y + 6, end - left, 34, 8, c.muted_line);
        self.round(left + 1, y + 7, end - left - 2, 32, 7, c.surface);
        let scope = if a.global_search {
            Action::Search
        } else {
            Action::GlobalSearch
        };
        if self.hovered(&scope) {
            self.round(left + 3, y + 9, 81, 28, 5, c.tint);
        }
        self.glyph('\u{e721}', left + 5, y + 7, 18, 31, c.secondary);
        self.label(
            if a.global_search {
                "全局搜索"
            } else {
                "当前目录"
            },
            left + 23,
            y + 7,
            50,
            31,
            a.fonts.small,
            c.secondary,
            DT_CENTER,
        );
        self.label(
            "▾",
            left + 73,
            y + 7,
            12,
            31,
            a.fonts.small,
            c.secondary,
            DT_CENTER,
        );
        self.fill(left + 86, y + 15, 1, 16, c.muted_line);
        self.hit(left, y + 6, 87, 34, scope);

        self.icon_button(
            '\u{e7a7}',
            layout.undo_x,
            y + 7,
            32,
            Action::Undo,
            a.undo_label().is_some(),
        );
        self.fill(layout.segment_x - 8, y + 15, 1, 16, c.muted_line);
        let start = layout.segment_x;
        let width = layout.segment_width;
        self.round(start, y + 6, width * 3, 34, 8, c.shelf);
        for (i, label) in ["单栏", "双栏", "三栏"].iter().enumerate() {
            let x = start + i as i32 * width;
            let active = a.count == i + 1;
            let action = Action::Count(i + 1);
            if active || self.hovered(&action) {
                self.round(
                    x + 2,
                    y + 8,
                    width - 4,
                    30,
                    6,
                    if active { c.tint } else { c.surface },
                );
            }
            let ink = if active { c.accent } else { c.secondary };
            let icon_x = if width > 36 {
                x + 7
            } else {
                x + (width - 18) / 2
            };
            let inside = if active {
                c.tint
            } else if self.hovered(&action) {
                c.surface
            } else {
                c.shelf
            };
            self.round(icon_x, y + 16, 18, 14, 2, ink);
            self.round(icon_x + 1, y + 17, 16, 12, 1, inside);
            for n in 1..=i {
                self.fill(icon_x + (18 * n / (i + 1)) as i32, y + 17, 1, 12, ink);
            }
            if width > 36 {
                self.label(
                    label,
                    x + 27,
                    y + 7,
                    width - 30,
                    32,
                    a.fonts.small,
                    ink,
                    DT_CENTER,
                );
            }
            self.hit(x, y + 6, width, 34, action);
        }
        self.fill(layout.caption_x - 8, y + 15, 1, 16, c.muted_line);
    }

    unsafe fn tabs(&mut self, i: usize, l: i32, r: i32) {
        let a = self.a;
        let c = self.colors;
        let pane = &a.panes[i];
        let top = a.tabs_y();
        let flush = a.panes_top() == 0
            && windows_sys::Win32::UI::WindowsAndMessaging::IsZoomed(a.hwnd) != 0;
        let hit_top = if flush { 0 } else { top + 1 };
        let button_top = if flush { 0 } else { top + 4 };
        let base = a.tab_strip(i);
        // Keep click regions tied to real tabs, including during and immediately after Escape.
        let mut x = base.left;
        for index in base.first..base.first + base.visible {
            self.hit(
                x,
                hit_top,
                base.width - 2,
                top + 33 - hit_top,
                Action::Tab(i, index),
            );
            if index == pane.tab && pane.tabs.len() > 1 {
                self.hit(
                    x + base.width - 27,
                    button_top,
                    23,
                    top + 27 - button_top,
                    Action::Close(i, index),
                );
            }
            x += base.width;
        }
        self.hit(x + 1, button_top, 25, top + 29 - button_top, Action::New(i));
        if base.overflow {
            self.hit(
                r - 27,
                button_top,
                24,
                top + 28 - button_top,
                Action::TabMenu(i),
            );
        }

        let preview = a.projected_tabs(i);
        let count = preview.count(pane.tabs.len());
        let active_slot = preview.selected(pane.tab, count);
        let strip = TabStrip::new(l, r, count, active_slot, base.first);
        let tab_w = strip.width;
        let range = strip.first..strip.first + strip.visible;
        let lifted = preview.insertion().filter(|slot| range.contains(slot));
        // Paint the lifted tab last so it can slide across a neighbor while the
        // other tabs already occupy their future slots.
        for slot in range.filter(|&slot| Some(slot) != lifted).chain(lifted) {
            let (source, index) = preview.item(i, slot);
            let selected = slot == active_slot;
            let incoming = preview.insertion() == Some(slot);
            let slot_x = strip.left + (slot - strip.first) as i32 * tab_w;
            let x = if incoming {
                a.dragged_tab_x(
                    i,
                    slot_x,
                    strip.left,
                    strip.left + (strip.visible - 1) as i32 * tab_w,
                )
            } else {
                slot_x
            };
            let action = Action::Tab(source, index);
            if self.accepts_file_drop(&action) {
                self.drop_highlight(x, top + 1, tab_w - 2, 32, 8);
            } else if incoming {
                self.round(x, top + 1, tab_w - 2, 32, 8, c.border);
                self.round(x + 1, top + 2, tab_w - 4, 30, 7, c.surface);
            } else if selected {
                self.round(x, top + 1, tab_w - 2, 32, 8, c.surface);
                self.fill(x, top + 23, tab_w - 2, 10, c.surface);
                if a.active == i {
                    let line = (tab_w - 12).clamp(1, 28);
                    self.round(x + (tab_w - line) / 2, top + 30, line, 3, 1, c.accent);
                }
            } else if self.hovered(&action) {
                self.round(x, top + 3, tab_w - 2, 28, 7, c.tint);
            } else if slot + 1 < strip.first + strip.visible && slot + 1 != active_slot {
                self.fill(x + tab_w - 2, top + 11, 1, 12, c.muted_line);
            }
            let location = a
                .lifted_location(i, slot)
                .unwrap_or_else(|| a.panes[source].tabs[index].location());
            let icon = match location {
                Location::Folder(_) => '\u{e8b7}',
                Location::Archive { .. } => '\u{f012}',
                Location::Search(_) => '\u{e774}',
                Location::LocalSearch { .. } => '\u{e721}',
            };
            let foreign = a.incoming_label(i, slot);
            self.glyph(
                foreign.map_or(icon, |(_, glyph)| glyph),
                x + 2,
                top + 2,
                27,
                28,
                if incoming || selected && a.active == i {
                    c.accent
                } else {
                    c.secondary
                },
            );
            let close = selected && !incoming && count > 1;
            self.label(
                &foreign.map_or_else(|| app::title(location), |(label, _)| label.to_owned()),
                x + 30,
                top + 2,
                tab_w - if close { 57 } else { 36 },
                28,
                if selected {
                    a.fonts.strong
                } else {
                    a.fonts.body
                },
                if selected { c.ink } else { c.secondary },
                DT_END_ELLIPSIS,
            );
            if close {
                self.draw_button(
                    '\u{e711}',
                    x + tab_w - 27,
                    top + 4,
                    23,
                    &Action::Close(i, index),
                    true,
                );
            }
        }
        x = strip.left + strip.visible as i32 * tab_w;
        self.draw_button('\u{e710}', x + 1, top + 4, 25, &Action::New(i), true);
        if strip.overflow {
            self.draw_button('\u{e70d}', r - 27, top + 4, 24, &Action::TabMenu(i), true);
        }
    }

    unsafe fn breadcrumbs(&mut self, i: usize, current: &Path, start: i32, end: i32) {
        let a = self.a;
        let c = self.colors;
        let trail = a.panes[i].current().trail().unwrap_or(current);
        let mut parts: Vec<_> = trail.ancestors().collect();
        parts.reverse();
        let current_index = parts
            .iter()
            .position(|&path| path == current)
            .unwrap_or(parts.len() - 1);
        let names: Vec<_> = parts
            .iter()
            .map(|path| {
                path.file_name()
                    .unwrap_or(path.as_os_str())
                    .to_string_lossy()
            })
            .collect();
        let widths: Vec<_> = names
            .iter()
            .map(|name| (self.measure(name, a.fonts.body) + 10).clamp(22, 167))
            .collect();
        let mut scroll = a.panes[i].breadcrumbs.get();
        let (first, last) = scroll.layout(&widths, current_index, start, end);
        a.panes[i].breadcrumbs.set(scroll);
        let clipped_left = first > 0;
        let clipped_right = last + 1 < parts.len();
        let mut x = start;
        let mut right = end;
        if clipped_left {
            self.icon_button(
                '\u{e712}',
                x,
                a.address_y() + 2,
                23,
                Action::Ancestors(i),
                true,
            );
            x += 26;
        } else if clipped_right {
            right -= 26;
            self.icon_button(
                '\u{e712}',
                right + 2,
                a.address_y() + 2,
                23,
                Action::Ancestors(i),
                true,
            );
        }
        for n in first..=last {
            if n > first {
                self.label(
                    "›",
                    x,
                    a.address_y(),
                    11,
                    28,
                    a.fonts.body,
                    c.ghost,
                    DT_CENTER,
                );
                x += 11;
            }
            let w = widths[n].min(right - x);
            let to = Action::Path(i, parts[n].to_owned());
            let fg = if n > current_index { c.ghost } else { c.ink };
            if self.accepts_file_drop(&to)
                || n == current_index && self.accepts_file_drop(&Action::Address(i))
            {
                self.drop_highlight(x, a.address_y() + 2, w, 25, 4);
            } else if n == current_index || self.hovered(&to) {
                self.round(
                    x,
                    a.address_y() + 2,
                    w,
                    25,
                    4,
                    if n == current_index { c.shelf } else { c.tint },
                );
            }
            self.label(
                &names[n],
                x + 4,
                a.address_y(),
                w - 7,
                28,
                a.fonts.body,
                fg,
                DT_END_ELLIPSIS,
            );
            self.hit(x, a.address_y(), w, 28, to);
            x += w;
        }
        self.hit(x, a.address_y(), right - x, 28, Action::Address(i));
    }

    unsafe fn navigation(&mut self, i: usize, l: i32, r: i32) {
        let a = self.a;
        let c = self.colors;
        let pane = &a.panes[i];
        if a.editing != Some(i) {
            let local_search = matches!(pane.location(), Location::LocalSearch { .. });
            let edit_x = r - 28;
            let end = edit_x - if local_search { 28 } else { 2 };
            if let Some(path) = pane.location().directory() {
                self.breadcrumbs(i, path, l + 6, end);
            } else if let Location::Search(query) = pane.location() {
                self.glyph('\u{e774}', l + 5, a.address_y(), 25, 28, c.accent);
                let label = format!("Everything   ›   {query}");
                self.label(
                    &label,
                    l + 33,
                    a.address_y(),
                    end - l - 36,
                    28,
                    a.fonts.body,
                    c.ink,
                    DT_END_ELLIPSIS,
                );
                let text_end = l + 33 + self.measure(&label, a.fonts.body);
                self.hit(
                    text_end,
                    a.address_y(),
                    end - text_end,
                    28,
                    Action::Address(i),
                );
            }
            if local_search {
                self.icon_button(
                    '\u{e711}',
                    edit_x - 27,
                    a.address_y() + 2,
                    24,
                    Action::ClearLocal(i),
                    true,
                );
            }
            self.icon_button(
                '\u{e70f}',
                edit_x,
                a.address_y() + 2,
                24,
                Action::Address(i),
                true,
            );
        }
        // Back/forward previews have their own line, so the remembered breadcrumb can
        // always use the full address field, including in a narrow three-pane layout.
        let y = a.address_y() + 30;
        let prev = pane.current().previous();
        let next = pane.current().next();
        self.icon_button('\u{e72b}', l + 4, y, 23, Action::Back(i), prev.is_some());
        self.icon_button(
            '\u{e72a}',
            l + 30,
            y,
            23,
            Action::Forward(i),
            next.is_some(),
        );
        let up = pane.location().directory().and_then(Path::parent).is_some();
        self.icon_button('\u{e74a}', r - 54, y, 23, Action::Up(i), up);
        self.icon_button('\u{e72c}', r - 28, y, 23, Action::Refresh(i), true);
        let mut x = l + 60;
        let available = r - 58 - x;
        let both = prev.is_some() && next.is_some();
        let show_next = !both || available >= 220;
        let field = if both && show_next {
            available / 2
        } else {
            available
        };
        for (location, caption, action) in [
            (prev, "返回", Action::Back(i)),
            (next.filter(|_| show_next), "前进", Action::Forward(i)),
        ] {
            if let Some(location) = location {
                if self.hovered(&action) {
                    self.round(x, y, field, 23, 4, c.shelf);
                }
                self.label(caption, x + 2, y, 28, 23, a.fonts.small, c.secondary, 0);
                self.label(
                    &app::full(location),
                    x + 32,
                    y,
                    field - 37,
                    23,
                    a.fonts.small,
                    c.ghost,
                    DT_PATH_ELLIPSIS,
                );
                self.hit(x, y, field, 23, action);
                x += field;
            }
        }
    }

    unsafe fn footer(&mut self, i: usize, l: i32, r: i32) {
        let a = self.a;
        let c = self.colors;
        let p = &a.panes[i];
        let y = a.panes_bottom() - 34;
        self.fill(l, y, r - l, 33, c.caption);
        self.fill(l, y, r - l, 1, c.muted_line);
        let selected = windows_sys::Win32::UI::WindowsAndMessaging::SendMessageW(
            p.list,
            windows_sys::Win32::UI::Controls::LVM_GETSELECTEDCOUNT,
            0,
            0,
        );
        let pages = p.total.div_ceil(a.settings.page_size.max(1)).max(1);
        let mut right = r - 9;
        if pages > 1 {
            let text = format!("{} / {}", p.page + 1, pages);
            let number_w = self.measure(&text, a.fonts.small) + 10;
            self.icon_button(
                '\u{e76c}',
                r - 29,
                y + 5,
                23,
                Action::Page(i, true),
                !p.pending && p.page + 1 < pages,
            );
            self.label(
                &text,
                r - 29 - number_w,
                y + 1,
                number_w,
                31,
                a.fonts.small,
                c.ink,
                DT_CENTER,
            );
            let back_x = r - 52 - number_w;
            self.icon_button(
                '\u{e76b}',
                back_x,
                y + 5,
                23,
                Action::Page(i, false),
                !p.pending && p.page > 0,
            );
            right = back_x - 5;
        }
        let summary = if p.archive_jobs > 0 {
            "正在处理压缩包…".into()
        } else if p.renaming > 0 {
            "正在重命名…".into()
        } else if p.pending && p.indexing {
            "正在建立目录索引…".into()
        } else if p.pending {
            "读取中…".into()
        } else if p.error.is_some() {
            "读取失败".into()
        } else if selected > 0 {
            let bytes: u64 = crate::list::selected(p.list)
                .iter()
                .filter_map(|&n| p.entries.get(n))
                .filter_map(|entry| entry.size)
                .sum();
            if bytes > 0 {
                format!(
                    "已选 {selected} 项（{}）  ·  共 {} 项",
                    crate::model::size_text(bytes),
                    p.total
                )
            } else {
                format!("已选 {selected} 项  ·  共 {} 项", p.total)
            }
        } else if matches!(p.location(), Location::Search(_))
            && p.entries.len()
                < a.settings.page_size.min(
                    p.total
                        .saturating_sub(p.page.saturating_mul(a.settings.page_size)),
                )
        {
            format!("本页 {} 项  ·  共命中 {} 项", p.entries.len(), p.total)
        } else {
            format!("共 {} 项", p.total)
        };
        self.label(
            &summary,
            l + 10,
            y + 1,
            right - l - 11,
            31,
            a.fonts.small,
            c.secondary,
            DT_END_ELLIPSIS,
        );
    }

    unsafe fn pane(&mut self, i: usize) {
        let a = self.a;
        let c = self.colors;
        let (left, right) = a.pane_edges(i);
        let l = left + GUTTER / 2;
        let r = right - GUTTER / 2;
        let top = a.panes_top() + 4;
        self.fill(l - 1, top, r - l + 2, a.panes_bottom() - top, c.muted_line);
        self.fill(l, top + 1, r - l, a.panes_bottom() - top - 2, c.surface);
        self.fill(l, top + 1, r - l, a.address_y() - top - 4, c.shelf);
        self.hit(l, top, r - l, a.list_y() - top, Action::Focus(i));
        self.tabs(i, l, r);
        self.navigation(i, l, r);
        self.fill(l, a.list_y() - 1, r - l, 1, c.muted_line);
        self.footer(i, l, r);
        if self.accepts_file_drop(&Action::Focus(i)) {
            // The gutter remains visible alongside the native list, even when it is full.
            let bottom = a.panes_bottom();
            self.fill(l - 2, top, 2, bottom - top, c.accent);
            self.fill(r, top, 2, bottom - top, c.accent);
            self.fill(l, top, r - l, 2, c.accent);
            self.fill(l, bottom - 2, r - l, 2, c.accent);
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct BreadcrumbScroll {
    bounds: (i32, i32),
    first: usize,
    max_first: usize,
    manual: bool,
    remainder: i32,
}

impl BreadcrumbScroll {
    fn layout(&mut self, widths: &[i32], current: usize, start: i32, end: i32) -> (usize, usize) {
        const SEPARATOR: i32 = 11;
        const OVERFLOW: i32 = 26;
        let last = widths.len() - 1;
        let available = (end - start).max(1);
        if widths.iter().sum::<i32>() + SEPARATOR * last as i32 <= available {
            *self = Self::default();
            return (0, last);
        }
        self.bounds = (start, end);
        let budget = (available - OVERFLOW).max(1);
        let fill_left = |mut first: usize, mut used: i32| {
            while first > 0 && used + SEPARATOR + widths[first - 1] <= budget {
                first -= 1;
                used += SEPARATOR + widths[first];
            }
            first
        };
        self.max_first = fill_left(last, widths[last].min(budget));
        // Start at the current directory on navigation. After a wheel gesture,
        // anchor the view on its first visible component until the path changes.
        let anchor = if self.manual {
            self.first.min(self.max_first)
        } else {
            current
        };
        let mut last = anchor;
        let mut used = widths[anchor].min(budget);
        while last + 1 < widths.len() && used + SEPARATOR + widths[last + 1] <= budget {
            last += 1;
            used += SEPARATOR + widths[last];
        }
        self.first = if self.manual {
            anchor
        } else {
            fill_left(anchor, used)
        };
        (self.first, last)
    }

    pub fn scrollable_at(&self, x: i32) -> bool {
        self.max_first > 0 && (self.bounds.0..self.bounds.1).contains(&x)
    }

    pub fn scroll(&mut self, delta: i32) -> bool {
        self.remainder += delta;
        let step = self.remainder / 120;
        self.remainder %= 120;
        let next = self
            .first
            .saturating_add_signed(step as isize)
            .min(self.max_first);
        if next == self.first {
            return false;
        }
        self.first = next;
        self.manual = true;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::{BreadcrumbScroll, ToolbarLayout};

    #[test]
    fn toolbar_controls_keep_usable_edit_and_caption_space() {
        for width in [744, 890, 989, 1000, 1370, 1920] {
            for side in [0, if width < 890 { 60 } else { 168 }] {
                for bottom in [false, true] {
                    let row = ToolbarLayout::new(width, side, bottom);
                    let (left, right) = row.search;
                    assert!(left >= side);
                    // Scope switch, padding and a readable native search field.
                    assert!(right - left >= 102 + 120);
                    assert!(right + 20 <= row.undo_x);
                    assert!(row.undo_x + 32 < row.segment_x);
                    assert!(row.segment_width >= 32);
                    assert!(row.segment_x + 3 * row.segment_width < row.caption_x);
                }
            }
        }
    }

    #[test]
    fn clipped_breadcrumb_keeps_the_active_directory_and_prefers_its_gray_tail() {
        let widths = [28, 45, 54, 39, 24];
        let breadcrumb_window = |widths: &[i32], current, available| {
            BreadcrumbScroll::default().layout(widths, current, 0, available)
        };
        assert_eq!(breadcrumb_window(&widths, 1, 260), (0, 4));
        assert_eq!(breadcrumb_window(&widths, 1, 206), (1, 3));
        assert_eq!(breadcrumb_window(&widths, 3, 45), (3, 3));
        assert_eq!(breadcrumb_window(&widths, 4, 112), (3, 4));
    }

    #[test]
    fn wheel_reaches_both_ends_and_accumulates_small_deltas() {
        let widths = [40, 36, 42, 33, 46, 39];
        let mut scroll = BreadcrumbScroll::default();
        assert_eq!(scroll.layout(&widths, 5, 16, 146), (4, 5));
        assert!(!scroll.scroll(-60));
        assert!(scroll.scroll(-60));
        assert_eq!(scroll.layout(&widths, 5, 16, 146), (3, 4));
        assert!(scroll.scroll(-1200));
        assert_eq!(scroll.layout(&widths, 5, 16, 146), (0, 1));
        assert!(!scroll.scroll(-120));
        assert!(scroll.scroll(1200));
        assert_eq!(scroll.layout(&widths, 5, 16, 146), (4, 5));
        assert!(!scroll.scrollable_at(15));
        assert!(scroll.scrollable_at(16));
        assert!(!scroll.scrollable_at(146));
        assert_eq!(scroll.layout(&widths, 2, 16, 800), (0, 5));
        assert!(!scroll.scrollable_at(100));
    }

    #[test]
    fn recency_hue_tracks_style_and_never_reads_as_orange_or_selection() {
        use super::{recency_background, ColorStyle, Palette, STYLES};
        for dark in [false, true] {
            let tops: Vec<u32> = STYLES
                .iter()
                .map(|&s| recency_background(s, dark, 5))
                .collect();
            for i in 0..tops.len() {
                for j in i + 1..tops.len() {
                    assert_ne!(
                        tops[i], tops[j],
                        "styles {i} and {j} share a recency hue (dark={dark})"
                    );
                }
            }
            for (i, &s) in STYLES.iter().enumerate() {
                assert_ne!(
                    tops[i],
                    Palette::styled(dark, s).tint,
                    "recency must not equal the selection tint (style {i}, dark={dark})"
                );
            }
        }
        let default = recency_background(ColorStyle::Celadon, false, 5);
        let g = ((default >> 8) & 255) as i32;
        let b = ((default >> 16) & 255) as i32;
        assert!(
            (g - b).abs() <= 20,
            "default recency should not read orange: {default:06x}"
        );
    }
}

struct BufferedPaint(bool);
impl Drop for BufferedPaint {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                BufferedPaintUnInit();
            }
        }
    }
}
thread_local! {
    static BUFFERED_PAINT: BufferedPaint = BufferedPaint(unsafe { BufferedPaintInit() >= 0 });
}

pub unsafe fn paint(a: &mut App) {
    let mut ps = PAINTSTRUCT::default();
    let dest = BeginPaint(a.hwnd, &mut ps);
    if dest.is_null() {
        return;
    }
    let mut dc = std::ptr::null_mut();
    let buffer = BUFFERED_PAINT.with(|session| {
        if session.0 {
            BeginBufferedPaint(
                dest,
                &ps.rcPaint,
                BPBF_COMPATIBLEBITMAP,
                std::ptr::null(),
                &mut dc,
            )
        } else {
            0
        }
    });
    if buffer == 0 {
        dc = dest;
    }
    let saved = SaveDC(dc);
    SelectObject(dc, GetStockObject(DC_BRUSH));
    SelectObject(dc, GetStockObject(NULL_PEN));
    SetBkMode(dc, TRANSPARENT as _);
    let colors = Palette::new(a.dark);
    let mut c = Canvas {
        a,
        colors,
        dc,
        dirty: ps.rcPaint,
        regions: Vec::new(),
    };
    c.fill(0, 0, a.width + 2, a.height + 2, colors.frame);
    c.sidebar();
    c.header();
    for i in 0..a.count {
        c.pane(i);
    }
    RestoreDC(dc, saved);
    if buffer != 0 {
        EndBufferedPaint(buffer, 1);
    }
    a.set_regions(c.regions);
    EndPaint(a.hwnd, &ps);
}
