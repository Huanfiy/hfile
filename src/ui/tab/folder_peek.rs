use super::{background, FileItem, FileMeta, MediaKind, TabView};
use crate::{config::Config, fs_ops::sort_entries, thumb::THUMB_MAX_EDGE};
use gtk4::{self as gtk, gdk, glib, graphene::Point, prelude::*};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    fs, io,
    path::Path,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

const GAP: i32 = 8;
// Only used after opening, to bridge the gap between a card and its panel.
const CROSSING_TIME: Duration = Duration::from_millis(180);

pub(super) struct FolderPeek {
    overlay: gtk::Overlay,
    session: RefCell<Option<Session>>,
    dismissed_at: Cell<Option<Point>>,
    dirty: Rc<Cell<bool>>,
}

struct Session {
    folder: FileItem,
    point: Point,
    timer: Option<glib::SourceId>,
    close_timer: Option<glib::SourceId>,
    cancel: Arc<AtomicBool>,
    panel: Option<(gtk::Box, glib::SignalHandlerId)>,
    grid: Option<PreviewGrid>,
}

impl Session {
    fn keep_open(&mut self) {
        if let Some(id) = self.close_timer.take() {
            id.remove();
        }
    }
}

impl FolderPeek {
    pub fn new(overlay: &gtk::Overlay) -> Self {
        Self {
            overlay: overlay.clone(),
            session: RefCell::default(),
            dismissed_at: Cell::default(),
            dirty: Rc::default(),
        }
    }

    pub fn hide(&self) {
        if let Some(mut session) = self.session.take() {
            session.cancel.store(true, Ordering::Relaxed);
            session.keep_open();
            if let Some(timer) = session.timer {
                timer.remove();
            }
            if let Some((panel, position)) = session.panel {
                self.overlay.disconnect(position);
                self.overlay.remove_overlay(&panel);
            }
        }
    }
}

impl TabView {
    pub fn dismiss_peek(&self) -> bool {
        let Some(point) = self.peek.session.borrow().as_ref().map(|s| s.point) else {
            return false;
        };
        // GTK sends motion to the newly uncovered card even if the pointer
        // hasn't moved. Don't reopen that card until the pointer leaves it.
        self.peek.dismissed_at.set(Some(point));
        self.peek.hide();
        true
    }

    pub(super) fn watch_folder(
        self: &Rc<Self>,
        motion: &gtk::EventControllerMotion,
        row: &gtk::ListItem,
    ) {
        let tab = self;
        // Follow the pointer during the delay, without restarting the timer.
        motion.connect_motion(glib::clone!(
            #[weak]
            tab,
            #[weak]
            row,
            move |motion, x, y| {
                if tab.jump_open()
                    || motion.current_event_state().intersects(
                        gdk::ModifierType::BUTTON1_MASK | gdk::ModifierType::BUTTON3_MASK,
                    )
                {
                    return;
                }
                let Some(item) = row
                    .item()
                    .and_downcast::<FileItem>()
                    .filter(FileItem::is_dir)
                else {
                    return;
                };
                let Some(widget) = motion.widget() else {
                    return;
                };
                if let Some(point) = tab.peek.dismissed_at.get() {
                    if widget
                        .compute_bounds(&tab.peek.overlay)
                        .is_some_and(|r| r.contains_point(&point))
                    {
                        return;
                    }
                    tab.peek.dismissed_at.set(None);
                }
                let Some(point) =
                    widget.compute_point(&tab.peek.overlay, &Point::new(x as f32, y as f32))
                else {
                    return;
                };
                if let Some(active) = tab
                    .peek
                    .session
                    .borrow_mut()
                    .as_mut()
                    .filter(|s| s.folder == item)
                {
                    active.keep_open();
                    active.point = point;
                    return;
                }
                tab.schedule_peek(item, point);
            }
        ));
        motion.connect_leave(glib::clone!(
            #[weak]
            tab,
            move |_| {
                tab.peek.dismissed_at.set(None);
                tab.leave_peek();
            }
        ));
    }

    fn leave_peek(self: &Rc<Self>) {
        let mut current = self.peek.session.borrow_mut();
        let Some(session) = current.as_mut() else {
            return;
        };
        if session.panel.is_none() {
            drop(current);
            self.peek.hide();
            return;
        }
        session.keep_open();
        let tab = Rc::downgrade(self);
        session.close_timer = Some(glib::timeout_add_local_once(CROSSING_TIME, move || {
            if let Some(tab) = tab.upgrade() {
                if let Some(session) = tab.peek.session.borrow_mut().as_mut() {
                    session.close_timer = None;
                }
                tab.peek.hide();
            }
        }));
    }

    fn schedule_peek(self: &Rc<Self>, folder: FileItem, point: Point) {
        self.peek.hide();
        let delay = self.state.config.borrow().folder_preview_delay_ms;
        self.peek.session.replace(Some(Session {
            folder,
            point,
            timer: None,
            close_timer: None,
            cancel: Arc::new(AtomicBool::new(false)),
            panel: None,
            grid: None,
        }));
        if delay == 0 {
            self.read_peek();
            return;
        }
        let tab = self;
        let timer = glib::timeout_add_local_once(
            Duration::from_millis(delay.into()),
            glib::clone!(
                #[weak]
                tab,
                move || tab.read_peek()
            ),
        );
        self.peek.session.borrow_mut().as_mut().unwrap().timer = Some(timer);
    }

    fn read_peek(self: &Rc<Self>) {
        let mut current = self.peek.session.borrow_mut();
        let Some(session) = current.as_mut() else {
            return;
        };
        session.timer = None;
        let cfg = self.state.config.borrow().clone();
        let path = session.folder.path();
        let stop = session.cancel.clone();
        let check = stop.clone();
        let tab = Rc::downgrade(self);
        background(
            move || read_entries(&path, &cfg, &stop),
            move |result| {
                if check.load(Ordering::Relaxed) {
                    return;
                }
                if let Some(tab) = tab.upgrade() {
                    tab.show_peek(result);
                }
            },
        );
    }

    fn show_peek(self: &Rc<Self>, result: io::Result<Vec<FileMeta>>) {
        let mut current = self.peek.session.borrow_mut();
        let Some(session) = current.as_mut() else {
            return;
        };
        let point = session.point;
        let panel = gtk::Box::new(gtk::Orientation::Vertical, 8);
        panel.add_css_class("folder-peek");
        let percent = self.state.config.borrow().folder_preview_percent as i32;
        let has_items = result.as_ref().is_ok_and(|items| !items.is_empty());
        if has_items && percent == 100 {
            panel.add_css_class("full-size");
        }
        let tab = self;
        let motion = gtk::EventControllerMotion::new();
        motion.connect_enter(glib::clone!(
            #[weak]
            tab,
            move |_, _, _| {
                if let Some(session) = tab.peek.session.borrow_mut().as_mut() {
                    session.keep_open();
                };
            }
        ));
        motion.connect_leave(glib::clone!(
            #[weak]
            tab,
            move |_| tab.leave_peek()
        ));
        motion.connect_motion(glib::clone!(
            #[weak]
            tab,
            move |motion, x, y| {
                if let Some(point) = motion.widget().and_then(|w| {
                    w.compute_point(&tab.peek.overlay, &Point::new(x as f32, y as f32))
                }) {
                    if let Some(session) = tab.peek.session.borrow_mut().as_mut() {
                        session.point = point;
                    }
                }
            }
        ));
        panel.add_controller(motion);
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let icon = gtk::Image::from_icon_name("folder-symbolic");
        icon.add_css_class("folder-glyph");
        header.append(&icon);
        let title = caption(&session.folder.name());
        title.add_css_class("list-name");
        title.set_xalign(0.0);
        header.append(&title);
        let status = match &result {
            Err(_) => "无法读取".into(),
            Ok(items) if items.is_empty() => "无可见项目".into(),
            Ok(items) if items.len() > 6 => format!("滚动浏览  ·  共 {} 项", items.len()),
            Ok(items) => format!("共 {} 项", items.len()),
        };
        let count = gtk::Label::new(Some(&status));
        count.add_css_class("status-text");
        header.append(&count);
        let close = gtk::Button::from_icon_name("window-close-symbolic");
        close.add_css_class("tab-close-btn");
        close.set_tooltip_text(Some("关闭预览 (Esc)"));
        close.connect_clicked(glib::clone!(
            #[weak]
            tab,
            move |_| {
                tab.dismiss_peek();
            }
        ));
        header.append(&close);
        panel.append(&header);
        if let Ok(entries) = result {
            if !entries.is_empty() {
                let grid = PreviewGrid::new(entries, &self.peek.dirty);
                panel.append(&grid.scroll);
                session.grid = Some(grid);
            }
        }
        let overlay = &self.peek.overlay;
        let position = overlay.connect_get_child_position(move |overlay, child| {
            if !child.has_css_class("folder-peek") {
                return None;
            }
            let (width, height) = (overlay.width(), overlay.height());
            let (w, h) = if has_items {
                (
                    (width * percent / 100).max(320),
                    (height * percent / 100).max(200),
                )
            } else {
                (330, child.measure(gtk::Orientation::Vertical, 330).1)
            };
            Some(gdk::Rectangle::new(
                offset(width, w, point.x() as i32),
                offset(height, h, point.y() as i32),
                w.min(width),
                h.min(height),
            ))
        });
        session.panel = Some((panel.clone(), position));
        drop(current);
        overlay.add_overlay(&panel);
    }

    pub(super) fn update_peek_viewport(&self) {
        if !self.peek.dirty.replace(false) {
            return;
        }
        if let Some(grid) = self
            .peek
            .session
            .borrow_mut()
            .as_mut()
            .and_then(|s| s.grid.as_mut())
        {
            grid.update(self);
        }
    }
}

// The scrollable canvas represents the whole directory. At most three rows
// own GTK widgets and decoding jobs (two full rows and a partial row).
struct PreviewGrid {
    entries: Vec<FileMeta>,
    scroll: gtk::ScrolledWindow,
    canvas: gtk::Fixed,
    visible: HashMap<usize, Tile>,
    size: (i32, i32),
}

struct Tile {
    widget: gtk::Box,
    _item: FileItem,
    cancel: Arc<AtomicBool>,
}

impl Drop for Tile {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl PreviewGrid {
    fn new(entries: Vec<FileMeta>, dirty: &Rc<Cell<bool>>) -> Self {
        let canvas = gtk::Fixed::new();
        let scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::External)
            .vscrollbar_policy(gtk::PolicyType::Automatic)
            .vexpand(true)
            .child(&canvas)
            .build();
        for adj in [scroll.hadjustment(), scroll.vadjustment()] {
            let flag = dirty.clone();
            adj.connect_changed(move |_| flag.set(true));
        }
        let flag = dirty.clone();
        scroll
            .vadjustment()
            .connect_value_changed(move |_| flag.set(true));
        dirty.set(true);
        Self {
            entries,
            scroll,
            canvas,
            visible: HashMap::new(),
            size: (0, 0),
        }
    }

    fn update(&mut self, tab: &TabView) {
        let (w, h) = (self.scroll.width(), self.scroll.height());
        if w <= 0 || h <= 0 {
            return;
        }
        let columns = match self.entries.len() {
            1 => 1,
            2 | 4 => 2,
            _ => 3,
        };
        let rows = self.entries.len().div_ceil(columns) as i32;
        let pitch = (h + GAP) / rows.min(2);
        let tile_w = (w + GAP) / columns as i32 - GAP;
        let tile_h = pitch - GAP;
        let resized = self.size != (w, h);
        if resized {
            self.size = (w, h);
            self.canvas.set_height_request(rows * pitch - GAP);
        }
        let top = self.scroll.vadjustment().value() as i32;
        let first = ((top + GAP) / pitch) as usize * columns;
        let end = (((top + h - 1) / pitch + 1) as usize * columns).min(self.entries.len());
        self.visible.retain(|i, tile| {
            if resized || !(first..end).contains(i) {
                self.canvas.remove(&tile.widget);
                false
            } else {
                true
            }
        });
        for i in first..end {
            self.visible.entry(i).or_insert_with(|| {
                let tile = Tile::new(tab, self.entries[i].clone(), tile_w, tile_h);
                let x = (i % columns) as i32 * (tile_w + GAP);
                let y = (i / columns) as i32 * pitch;
                self.canvas.put(&tile.widget, x as f64, y as f64);
                tile
            });
        }
    }
}

impl Tile {
    fn new(tab: &TabView, meta: FileMeta, width: i32, height: i32) -> Self {
        let item = FileItem::new(meta);
        let cancel = Arc::new(AtomicBool::new(false));
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 0);
        widget.set_size_request(width, height);
        let frame = gtk::Overlay::new();
        frame.add_css_class("thumb-frame");
        frame.set_overflow(gtk::Overflow::Hidden);
        frame.set_vexpand(true);
        let icon = gtk::Image::from_icon_name(item.kind().icon_name());
        icon.add_css_class(if item.is_dir() {
            "folder-glyph"
        } else {
            "file-glyph"
        });
        icon.set_pixel_size(32);
        frame.set_child(Some(&icon));
        if item.supports_thumb() && !MediaKind::is_svg(&item.ext_lower()) {
            let picture = gtk::Picture::new();
            picture.set_content_fit(gtk::ContentFit::Contain);
            frame.add_overlay(&picture);
            item.connect_local("thumb-updated", false, move |args| {
                let item = args[0].get::<FileItem>().ok()?;
                picture.set_paintable(item.texture().as_ref());
                icon.set_visible(false);
                None
            });
            let edge = (width.max(height) as u32)
                .div_ceil(THUMB_MAX_EDGE)
                .clamp(1, 6)
                * THUMB_MAX_EDGE;
            tab.request_thumbnail_for_item(&item, cancel.clone(), edge);
        }
        widget.append(&frame);
        let name = caption(&item.name());
        name.add_css_class("card-name");
        widget.append(&name);
        Self {
            widget,
            _item: item,
            cancel,
        }
    }
}

fn offset(available: i32, size: i32, pointer: i32) -> i32 {
    let room = (available - size).max(0);
    if pointer + 20 <= room {
        pointer + 12
    } else if pointer >= size + 20 {
        (pointer - size - 12).min(room)
    } else {
        room / 2
    }
}

fn caption(name: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(name)
        .single_line_mode(true)
        .hexpand(true)
        .max_width_chars(1)
        .ellipsize(gtk::pango::EllipsizeMode::Middle)
        .build()
}

// Only list direct children. Never follow links to external media on hover.
fn read_entries(path: &Path, cfg: &Config, stop: &AtomicBool) -> io::Result<Vec<FileMeta>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(path)? {
        if stop.load(Ordering::Relaxed) {
            return Ok(Vec::new());
        }
        let entry = entry?;
        if !cfg.show_hidden && entry.file_name().as_encoded_bytes().starts_with(b".") {
            continue;
        }
        let kind = entry.file_type()?;
        if !kind.is_dir() && !kind.is_file() {
            continue;
        }
        if let Some(meta) = FileMeta::from_dir_entry(entry) {
            entries.push(meta);
        }
    }
    sort_entries(&mut entries, cfg.sort_by, cfg.sort_asc, cfg.dirs_first);
    Ok(entries)
}
