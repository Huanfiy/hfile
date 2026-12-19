mod dialogs;
mod dir_jump;
mod folder_peek;
mod grid_zoom;

use grid_zoom::GridLayout;

use super::{background, worker_reply};
use crate::archive::is_extractable;
use crate::config::{shorten_home, user_home, ViewMode};
use crate::fs_ops::{
    create_folder, encode_gnome_copied_files, encode_uri_list, format_duration, format_mtime,
    format_size, open_in_terminal, open_new_window, open_with_default_app,
    parse_gnome_copied_files, parse_uri_list, paste_paths, rename_path, scan_directory,
    sort_entries, trash_paths, FileMeta, MediaKind,
};
use crate::model::FileItem;
use crate::session::TabSnapshot;
use crate::ui::{rgba_to_texture, AppState};
use gtk4::gdk;
use gtk4::gio;
use gtk4::glib;
use gtk4::prelude::*;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

struct ThumbRequest {
    edge: u32,
    cancel: Arc<AtomicBool>,
}

impl Drop for ThumbRequest {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

struct GridCell {
    thumb_frame: gtk4::Overlay,
    picture: gtk4::Picture,
    fallback_icon: gtk4::Image,
    video_badge: gtk4::Label,
    kind_badge: gtk4::Label,
    scrub_bar: gtk4::ProgressBar,
    name_label: gtk4::Label,
    bound_item: Option<FileItem>,
    thumb_signal: Option<glib::SignalHandlerId>,
    thumb_request: Option<ThumbRequest>,
    hover_cancel: Option<Arc<crate::thumb::HoverCancel>>,
    hover_timer: Option<glib::SourceId>,
    strip_timer: Option<glib::SourceId>,
    strip_frames: Vec<gdk::Texture>,
    strip_idx: usize,
}

impl GridCell {
    fn stop_hover(&mut self) {
        if let Some(c) = self.hover_cancel.take() {
            c.cancel();
        }
        if let Some(id) = self.hover_timer.take() {
            id.remove();
        }
        if let Some(id) = self.strip_timer.take() {
            id.remove();
        }
        self.strip_frames.clear();
        self.strip_idx = 0;
        self.scrub_bar.set_visible(false);
        if let Some(item) = &self.bound_item {
            if let Some(tex) = item.texture() {
                self.picture.set_paintable(Some(&tex));
            }
        }
    }

    fn unbind(&mut self) {
        self.stop_hover();
        self.thumb_request = None;
        if let (Some(item), Some(sig)) = (self.bound_item.take(), self.thumb_signal.take()) {
            item.disconnect(sig);
        }
        self.picture.set_paintable(gdk::Paintable::NONE);
        self.picture.set_visible(false);
        self.fallback_icon.set_visible(true);
        self.video_badge.set_visible(false);
        self.kind_badge.set_visible(false);
    }

    fn apply_grid_layout(&self, layout: GridLayout) {
        let width = layout.width as i32;
        // In column mode let GTK distribute the available width, even when
        // shrinking a window whose previous allocation was much wider.
        let minimum = if layout.large {
            crate::config::Config::MIN_THUMB as i32
        } else {
            width
        };
        let height = if layout.columns == 1 {
            width * 9 / 16
        } else {
            width * 2 / 3
        };
        self.thumb_frame.set_size_request(minimum, height);
        self.picture.set_content_fit(if layout.large {
            gtk4::ContentFit::Contain
        } else {
            gtk4::ContentFit::Cover
        });
        self.fallback_icon
            .set_pixel_size((width * 2 / 5).clamp(36, 72));
    }

    fn refresh_visual(&self, item: &FileItem) {
        if let Some(tex) = item.texture() {
            self.picture.set_paintable(Some(&tex));
            self.picture.set_visible(true);
            self.fallback_icon.set_visible(false);
        } else {
            self.picture.set_paintable(gdk::Paintable::NONE);
            self.picture.set_visible(false);
            self.fallback_icon.set_visible(true);
        }

        if item.kind() == MediaKind::Video {
            let dur = format_duration(item.duration_ms());
            if dur.is_empty() {
                self.video_badge.set_label("▶");
            } else {
                self.video_badge.set_label(&format!("▶ {}", dur));
            }
            self.video_badge.set_visible(true);
            self.kind_badge.set_visible(false);
        } else {
            self.video_badge.set_visible(false);
            if !item.supports_thumb() && !item.ext_lower().is_empty() {
                self.kind_badge.set_label(&item.ext_lower().to_uppercase());
                self.kind_badge.set_visible(true);
            } else {
                self.kind_badge.set_visible(false);
            }
        }
    }
}

struct ListCell {
    picture: gtk4::Picture,
    fallback_icon: gtk4::Image,
    name_label: gtk4::Label,
    kind_label: gtk4::Label,
    size_label: gtk4::Label,
    mtime_label: gtk4::Label,
    bound_item: Option<FileItem>,
    thumb_signal: Option<glib::SignalHandlerId>,
    thumb_request: Option<ThumbRequest>,
}

impl ListCell {
    fn unbind(&mut self) {
        self.thumb_request = None;
        if let (Some(item), Some(sig)) = (self.bound_item.take(), self.thumb_signal.take()) {
            item.disconnect(sig);
        }
        self.picture.set_paintable(gdk::Paintable::NONE);
        self.picture.set_visible(false);
        self.fallback_icon.set_visible(true);
    }

    fn refresh_visual(&self, item: &FileItem) {
        if let Some(tex) = item.texture() {
            self.picture.set_paintable(Some(&tex));
            self.picture.set_visible(true);
            self.fallback_icon.set_visible(false);
        } else {
            self.picture.set_paintable(gdk::Paintable::NONE);
            self.picture.set_visible(false);
            self.fallback_icon.set_visible(true);
        }
    }
}

pub struct TabCallbacks {
    pub on_title_changed: Box<dyn Fn(u64, String)>,
    pub on_status_changed: Box<dyn Fn()>,
    pub on_toast: Box<dyn Fn(String)>,
    pub on_open_new_tab: Box<dyn Fn(PathBuf)>,
    pub on_pin: Box<dyn Fn(PathBuf, bool)>,
    pub on_quicklook: Box<dyn Fn(Vec<FileMeta>, usize)>,
    pub on_thumb_size_changed: Box<dyn Fn()>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scan {
    Visit,
    Reload,
    Monitor,
}

pub struct TabView {
    pub id: u64,
    pub root: gtk4::Box,
    state: Rc<AppState>,
    callbacks: Rc<TabCallbacks>,
    current_dir: RefCell<PathBuf>,
    history_back: RefCell<Vec<PathBuf>>,
    history_fwd: RefCell<Vec<PathBuf>>,
    all_entries: RefCell<Vec<FileMeta>>,
    list_store: gio::ListStore,
    selection: gtk4::MultiSelection,
    content_stack: gtk4::Stack,
    peek: folder_peek::FolderPeek,
    grid_scroll: gtk4::ScrolledWindow,
    list_scroll: gtk4::ScrolledWindow,
    grid_view: gtk4::GridView,
    grid_layout: Cell<GridLayout>,
    list_view: gtk4::ListView,
    empty_title: gtk4::Label,
    empty_sub: gtk4::Label,
    back_btn: gtk4::Button,
    fwd_btn: gtk4::Button,
    up_btn: gtk4::Button,
    star: gtk4::Button,
    path_stack: gtk4::Stack,
    crumb_box: gtk4::Box,
    path_entry: gtk4::Entry,
    jump: dir_jump::Jump,
    search_entry: gtk4::SearchEntry,
    filter_text: RefCell<String>,
    dir_monitor: RefCell<Option<gio::FileMonitor>>,
    refresh_timer: RefCell<Option<glib::SourceId>>,
    scanning: Cell<bool>,
    scan_gen: Arc<AtomicU64>,
    viewport_dirty: Rc<Cell<bool>>,
    grid_cells: Rc<RefCell<HashMap<usize, Rc<RefCell<GridCell>>>>>,
    list_cells: Rc<RefCell<HashMap<usize, Rc<RefCell<ListCell>>>>>,
    context_popover: RefCell<Option<gtk4::Popover>>,
}

impl TabView {
    pub fn new(
        id: u64,
        initial: TabSnapshot,
        state: Rc<AppState>,
        callbacks: Rc<TabCallbacks>,
        window_overlay: &gtk4::Overlay,
    ) -> Rc<Self> {
        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        root.set_hexpand(true);
        root.set_vexpand(true);

        // Floating glass toolbar (navigation + breadcrumbs/path + filter search)
        let toolbar = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        toolbar.add_css_class("glass-toolbar");

        let back_btn = gtk4::Button::from_icon_name("go-previous-symbolic");
        back_btn.add_css_class("glass-btn");
        back_btn.set_tooltip_text(Some("后退 (Alt+← / 鼠标后退键)"));
        back_btn.set_sensitive(false);

        let fwd_btn = gtk4::Button::from_icon_name("go-next-symbolic");
        fwd_btn.add_css_class("glass-btn");
        fwd_btn.set_tooltip_text(Some("前进 (Alt+→ / 鼠标前进键)"));
        fwd_btn.set_sensitive(false);

        let up_btn = gtk4::Button::from_icon_name("go-up-symbolic");
        up_btn.add_css_class("glass-btn");
        up_btn.set_tooltip_text(Some("上级目录 (Alt+↑)"));

        let path_stack = gtk4::Stack::new();
        path_stack.set_hexpand(true);
        path_stack.set_transition_type(gtk4::StackTransitionType::Crossfade);
        path_stack.set_transition_duration(80);

        let crumb_scroll = gtk4::ScrolledWindow::new();
        crumb_scroll.set_policy(gtk4::PolicyType::Automatic, gtk4::PolicyType::Never);
        crumb_scroll.set_hexpand(true);
        crumb_scroll.add_css_class("crumb-bar");

        let crumb_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 1);
        crumb_box.set_hexpand(true);
        crumb_scroll.set_child(Some(&crumb_box));

        let path_entry = gtk4::Entry::new();
        path_entry.add_css_class("glass-entry");
        path_entry.set_hexpand(true);
        path_entry.set_placeholder_text(Some("输入目录名或路径，空格分隔关键词"));

        path_stack.add_named(&crumb_scroll, Some("crumbs"));
        path_stack.add_named(&path_entry, Some("entry"));

        let edit_path_btn = gtk4::Button::from_icon_name("document-edit-symbolic");
        edit_path_btn.add_css_class("glass-btn");
        edit_path_btn.set_tooltip_text(Some("编辑路径 (Ctrl+L)"));

        let search_entry = gtk4::SearchEntry::new();
        search_entry.add_css_class("glass-entry");
        search_entry.set_placeholder_text(Some("过滤当前目录 (Ctrl+F)"));
        search_entry.set_width_request(200);

        let term_btn = gtk4::Button::from_icon_name("utilities-terminal-symbolic");
        term_btn.add_css_class("glass-btn");
        term_btn.set_tooltip_text(Some("在终端打开当前目录 (F4)"));

        let star = gtk4::Button::new();
        star.add_css_class("glass-btn");
        toolbar.append(&back_btn);
        toolbar.append(&fwd_btn);
        toolbar.append(&up_btn);
        toolbar.append(&path_stack);
        toolbar.append(&star);
        toolbar.append(&edit_path_btn);
        toolbar.append(&search_entry);
        toolbar.append(&term_btn);

        // Data model
        let list_store = gio::ListStore::new::<FileItem>();
        let selection = gtk4::MultiSelection::new(Some(list_store.clone()));

        let grid_cells: Rc<RefCell<HashMap<usize, Rc<RefCell<GridCell>>>>> =
            Rc::new(RefCell::new(HashMap::new()));
        let list_cells: Rc<RefCell<HashMap<usize, Rc<RefCell<ListCell>>>>> =
            Rc::new(RefCell::new(HashMap::new()));

        let grid_factory = gtk4::SignalListItemFactory::new();
        let grid_view =
            gtk4::GridView::new(None::<gtk4::SelectionModel>, Some(grid_factory.clone()));
        grid_view.add_css_class("hfile-grid");
        grid_view.set_enable_rubberband(true);
        let grid_layout = {
            let cfg = state.config.borrow();
            GridLayout::new(&cfg, cfg.window_width as u32)
        };
        grid_view.set_min_columns(1);
        grid_view.set_max_columns(grid_layout.columns);
        grid_view.set_single_click_activate(false);

        let grid_scroll = gtk4::ScrolledWindow::new();
        grid_scroll.add_css_class("hfile-scroll");
        grid_scroll.set_hexpand(true);
        grid_scroll.set_vexpand(true);
        grid_scroll.set_child(Some(&grid_view));

        let list_factory = gtk4::SignalListItemFactory::new();
        let list_view =
            gtk4::ListView::new(None::<gtk4::SelectionModel>, Some(list_factory.clone()));
        list_view.add_css_class("hfile-list");
        list_view.set_enable_rubberband(true);
        list_view.set_single_click_activate(false);

        let list_scroll = gtk4::ScrolledWindow::new();
        list_scroll.add_css_class("hfile-scroll");
        list_scroll.set_hexpand(true);
        list_scroll.set_vexpand(true);
        list_scroll.set_child(Some(&list_view));

        let empty_page = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        empty_page.set_hexpand(true);
        empty_page.set_vexpand(true);
        let empty_box = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        empty_box.set_halign(gtk4::Align::Center);
        empty_box.set_valign(gtk4::Align::Center);
        empty_box.set_hexpand(true);
        empty_box.set_vexpand(true);
        let empty_icon = gtk4::Image::from_icon_name("folder-open-symbolic");
        empty_icon.set_pixel_size(48);
        empty_icon.add_css_class("file-glyph");
        let empty_title = gtk4::Label::new(Some("空目录"));
        empty_title.add_css_class("empty-state-title");
        let empty_sub = gtk4::Label::new(Some("这里还没有文件"));
        empty_sub.add_css_class("empty-state-sub");
        empty_box.append(&empty_icon);
        empty_box.append(&empty_title);
        empty_box.append(&empty_sub);
        empty_page.append(&empty_box);

        let content_stack = gtk4::Stack::new();
        content_stack.set_hexpand(true);
        content_stack.set_vexpand(true);
        content_stack.add_named(&grid_scroll, Some("grid"));
        content_stack.add_named(&list_scroll, Some("list"));
        content_stack.add_named(&empty_page, Some("empty"));

        root.append(&toolbar);
        let content = gtk4::Overlay::new();
        content.set_child(Some(&content_stack));
        let jump = dir_jump::Jump::new(&content, &path_stack);
        root.append(&content);

        let tab = Rc::new(Self {
            id,
            root,
            state,
            callbacks,
            current_dir: RefCell::new(initial.path.clone()),
            history_back: RefCell::new(initial.back),
            history_fwd: RefCell::new(initial.forward),
            all_entries: RefCell::new(Vec::new()),
            list_store,
            selection,
            content_stack,
            peek: folder_peek::FolderPeek::new(window_overlay),
            grid_scroll,
            list_scroll,
            grid_view,
            grid_layout: Cell::new(grid_layout),
            list_view,
            empty_title,
            empty_sub,
            back_btn,
            fwd_btn,
            up_btn,
            star,
            path_stack,
            crumb_box,
            path_entry,
            jump,
            search_entry,
            filter_text: RefCell::new(String::new()),
            dir_monitor: RefCell::new(None),
            refresh_timer: RefCell::new(None),
            scanning: Cell::new(false),
            scan_gen: Arc::new(AtomicU64::new(0)),
            viewport_dirty: Rc::new(Cell::new(true)),
            grid_cells,
            list_cells,
            context_popover: RefCell::new(None),
        });

        tab.setup_grid_factory(&grid_factory);
        tab.setup_list_factory(&list_factory);
        tab.wire_events(&term_btn, &empty_page);
        tab.wire_jump(&edit_path_btn);
        tab.watch_viewport();
        tab.apply_view_mode();
        tab.show_dir(initial.path, false);
        tab
    }

    pub fn snapshot(&self) -> TabSnapshot {
        TabSnapshot::new(
            self.current_dir(),
            &self.history_back.borrow(),
            &self.history_fwd.borrow(),
        )
    }

    pub fn current_dir(&self) -> PathBuf {
        self.current_dir.borrow().clone()
    }

    pub fn title(&self) -> String {
        Self::folder_title(&self.current_dir.borrow())
    }

    pub fn folder_title(dir: &Path) -> String {
        if dir == user_home() {
            return "主目录".to_string();
        }
        dir.file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .unwrap_or_else(|| dir.display().to_string())
    }

    pub fn status_summary(&self) -> String {
        let total = self.list_store.n_items();
        let sel_items = self.selected_items();
        let filter = self.filter_text.borrow();
        let filter_part = if filter.is_empty() {
            String::new()
        } else {
            format!("（已过滤：\"{}\"）", filter)
        };
        if sel_items.is_empty() {
            format!("共 {} 项{}", total, filter_part)
        } else if let [item] = sel_items.as_slice() {
            let size = match (item.is_dir(), item.size()) {
                (true, _) => String::new(),
                (false, bytes) if bytes < 1024 => format!("{}  ·  ", format_size(bytes)),
                (false, bytes) => format!("{}（{} 字节）  ·  ", format_size(bytes), bytes),
            };
            format!("共 {total} 项  ·  {size}{}{filter_part}", item.name())
        } else {
            let total_bytes: u64 = sel_items
                .iter()
                .filter(|i| !i.is_dir())
                .map(|i| i.size())
                .sum();
            let file_count = sel_items.iter().filter(|i| !i.is_dir()).count();
            if file_count > 0 {
                format!(
                    "已选 {} 项（{}） / 共 {} 项{}",
                    sel_items.len(),
                    format_size(total_bytes),
                    total,
                    filter_part
                )
            } else {
                format!(
                    "已选 {} 项 / 共 {} 项{}",
                    sel_items.len(),
                    total,
                    filter_part
                )
            }
        }
    }

    pub fn focus_content(&self) {
        match self.state.config.borrow().view_mode {
            ViewMode::Grid => {
                self.grid_view.grab_focus();
            }
            ViewMode::List => {
                self.list_view.grab_focus();
            }
        }
    }

    pub fn focus_search(&self) {
        self.search_entry.grab_focus();
        self.search_entry.select_region(0, -1);
    }

    pub fn apply_view_mode(&self) {
        self.peek.hide();
        if self.list_store.n_items() == 0 {
            self.content_stack.set_visible_child_name("empty");
            return;
        }
        match self.state.config.borrow().view_mode {
            ViewMode::Grid => {
                self.list_view.set_model(gtk4::SelectionModel::NONE);
                self.grid_view.set_model(Some(&self.selection));
                self.content_stack.set_visible_child_name("grid");
            }
            ViewMode::List => {
                self.grid_view.set_model(gtk4::SelectionModel::NONE);
                self.list_view.set_model(Some(&self.selection));
                self.content_stack.set_visible_child_name("list");
            }
        }
    }

    pub fn apply_grid_zoom(&self) -> bool {
        let width = self.grid_view.width();
        if width <= 0 {
            return false;
        }
        let layout = GridLayout::new(&self.state.config.borrow(), width as u32);
        if self.grid_layout.replace(layout) == layout {
            return false;
        }
        self.viewport_dirty.set(true);
        if self.grid_view.max_columns() != layout.columns {
            self.grid_view.set_max_columns(layout.columns);
        }
        for cell in self.grid_cells.borrow().values() {
            cell.borrow().apply_grid_layout(layout);
        }
        true
    }

    pub fn navigate_to(self: &Rc<Self>, target: PathBuf, push_history: bool) {
        let resolved = if target.exists() {
            target
        } else {
            (self.callbacks.on_toast)(format!("目录不存在：{}", target.display()));
            return;
        };
        if !resolved.is_dir() {
            let _ = open_with_default_app(&resolved);
            return;
        }

        self.show_dir(resolved, push_history);
    }

    pub fn toggle_pin(&self) {
        let path = self.current_dir();
        let pinned = self.state.config.borrow().pinned_paths.contains(&path);
        (self.callbacks.on_pin)(path, !pinned);
    }

    pub fn update_star(&self) {
        let pinned = self
            .state
            .config
            .borrow()
            .pinned_paths
            .contains(&self.current_dir.borrow());
        if pinned {
            self.star.set_icon_name("starred-symbolic");
            self.star
                .set_tooltip_text(Some("取消收藏当前目录 (Ctrl+D)"));
            self.star.add_css_class("starred");
        } else {
            self.star.set_icon_name("non-starred-symbolic");
            self.star.set_tooltip_text(Some("收藏当前目录 (Ctrl+D)"));
            self.star.remove_css_class("starred");
        }
    }

    // A bookmark may be on an unmounted drive. Let the async scan report
    // errors rather than probing it on startup or launching a replacement file.
    pub fn show_dir(self: &Rc<Self>, resolved: PathBuf, push_history: bool) {
        if push_history {
            let old = self.current_dir.borrow().clone();
            if old != resolved {
                self.history_back.borrow_mut().push(old);
                self.history_fwd.borrow_mut().clear();
            }
        }

        if *self.current_dir.borrow() != resolved {
            self.all_entries.borrow_mut().clear();
            self.list_store.remove_all();
            self.grid_scroll.vadjustment().set_value(0.0);
            self.list_scroll.vadjustment().set_value(0.0);
        }
        self.current_dir.replace(resolved.clone());
        self.filter_text.borrow_mut().clear();
        self.search_entry.set_text("");
        self.dismiss_jump();
        self.rebuild_breadcrumbs(&resolved);
        self.update_nav_buttons();
        self.update_star();
        (self.callbacks.on_title_changed)(self.id, self.title());
        self.watch_dir(&resolved);
        self.load_dir(Scan::Visit);
    }

    pub fn go_back(self: &Rc<Self>) {
        self.step_history(&self.history_back, &self.history_fwd);
    }

    pub fn go_forward(self: &Rc<Self>) {
        self.step_history(&self.history_fwd, &self.history_back);
    }

    fn step_history(self: &Rc<Self>, from: &RefCell<Vec<PathBuf>>, to: &RefCell<Vec<PathBuf>>) {
        let next = from.borrow_mut().pop();
        if let Some(dir) = next {
            to.borrow_mut().push(self.current_dir());
            // A restored destination is always a directory, never a file to launch.
            self.show_dir(dir, false);
        }
    }

    pub fn go_up(self: &Rc<Self>) {
        let parent = self.current_dir.borrow().parent().map(|p| p.to_path_buf());
        if let Some(p) = parent {
            self.navigate_to(p, true);
        }
    }

    pub fn go_home(self: &Rc<Self>) {
        self.navigate_to(user_home(), true);
    }

    pub fn reload(self: &Rc<Self>) {
        self.load_dir(Scan::Reload);
    }

    fn watch_dir(self: &Rc<Self>, dir: &Path) {
        if let Some(old) = self.dir_monitor.take() {
            old.cancel();
        }
        let Ok(monitor) = gio::File::for_path(dir)
            .monitor_directory(gio::FileMonitorFlags::WATCH_MOVES, gio::Cancellable::NONE)
        else {
            return; // Manual reload still works on filesystems without monitors.
        };
        let weak = Rc::downgrade(self);
        monitor.connect_changed(move |_, _, _, _| {
            if let Some(tab) = weak.upgrade() {
                tab.queue_refresh();
            }
        });
        self.dir_monitor.replace(Some(monitor));
    }

    fn queue_refresh(self: &Rc<Self>) {
        // Batch bursts, and keep one trailing scan for changes during a slow read.
        if self.refresh_timer.borrow().is_some() {
            return;
        }
        let weak = Rc::downgrade(self);
        let timer = glib::timeout_add_local(Duration::from_millis(150), move || {
            let Some(tab) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if tab.scanning.get() {
                return glib::ControlFlow::Continue;
            }
            tab.refresh_timer.take();
            tab.load_dir(Scan::Monitor);
            glib::ControlFlow::Break
        });
        self.refresh_timer.replace(Some(timer));
    }

    fn load_dir(self: &Rc<Self>, scan: Scan) {
        if let Some(timer) = self.refresh_timer.take() {
            timer.remove();
        }
        self.scanning.set(true);
        let dir = self.current_dir();
        let gen = if scan == Scan::Monitor {
            // A redundant notification must not cancel in-flight thumbnails.
            self.scan_gen.load(Ordering::Relaxed)
        } else {
            self.peek.hide();
            self.scan_gen.fetch_add(1, Ordering::SeqCst) + 1
        };
        let tab_weak = Rc::downgrade(self);
        background(
            move || scan_directory(&dir),
            move |result| {
                let Some(tab) = tab_weak.upgrade() else {
                    return;
                };
                if tab.scan_gen.load(Ordering::Relaxed) != gen {
                    return;
                }
                tab.scanning.set(false);
                match result {
                    Ok(entries) => {
                        if scan == Scan::Monitor && entries == *tab.all_entries.borrow() {
                            return;
                        }
                        tab.all_entries.replace(entries);
                        tab.update_list_model(scan == Scan::Monitor);
                        if scan == Scan::Visit {
                            tab.record_visit();
                        }
                    }
                    Err(err) => {
                        tab.all_entries.borrow_mut().clear();
                        tab.list_store.remove_all();
                        tab.empty_title.set_label("无法读取目录");
                        tab.empty_sub.set_label(&err);
                        tab.content_stack.set_visible_child_name("empty");
                        (tab.callbacks.on_status_changed)();
                    }
                }
            },
        );
    }

    pub fn rebuild_list_model(&self) {
        self.update_list_model(false);
    }

    fn update_list_model(&self, keep_selection: bool) {
        let cfg = self.state.config.borrow().clone();
        let filter = self.filter_text.borrow().to_lowercase();
        let all = self.all_entries.borrow();

        let mut visible: Vec<FileMeta> = all
            .iter()
            .filter(|e| cfg.show_hidden || !e.hidden)
            .filter(|e| filter.is_empty() || e.name_lower.contains(&filter))
            .cloned()
            .collect();

        sort_entries(&mut visible, cfg.sort_by, cfg.sort_asc, cfg.dirs_first);

        // Restore by path, not index: a removed selection must not jump to its neighbor.
        let selected = gtk4::Bitset::new_empty();
        if keep_selection {
            let paths: HashSet<_> = self.selected_paths().into_iter().collect();
            for (i, entry) in visible.iter().enumerate() {
                if paths.contains(&entry.path) {
                    selected.add(i as u32);
                }
            }
        }
        let items: Vec<FileItem> = visible.into_iter().map(FileItem::new).collect();
        let old_len = self.list_store.n_items();
        self.list_store.splice(0, old_len, &items);
        if !selected.is_empty() {
            self.selection.set_selection(&selected, &selected);
        }

        if items.is_empty() {
            if !filter.is_empty() {
                self.empty_title.set_label("无匹配结果");
                self.empty_sub.set_label("换个关键词或按 Esc 清空过滤");
            } else {
                self.empty_title.set_label("空目录");
                self.empty_sub.set_label("右键可新建文件夹或粘贴文件");
            }
            self.content_stack.set_visible_child_name("empty");
        } else {
            self.apply_view_mode();
        }
        (self.callbacks.on_status_changed)();
    }

    pub fn selected_items(&self) -> Vec<FileItem> {
        let bs = self.selection.selection();
        let mut out = Vec::new();
        let mut iter = gtk4::BitsetIter::init_first(&bs);
        while let Some((mut it, pos)) = iter {
            if let Some(obj) = self.list_store.item(pos) {
                if let Ok(item) = obj.downcast::<FileItem>() {
                    out.push(item);
                }
            }
            iter = it.next().map(|next_pos| (it, next_pos));
        }
        out
    }

    pub fn selected_paths(&self) -> Vec<PathBuf> {
        self.selected_items()
            .into_iter()
            .map(|i| i.path())
            .collect()
    }

    pub fn select_all(&self) {
        self.selection.select_all();
        (self.callbacks.on_status_changed)();
    }

    pub fn trigger_quicklook(&self) {
        self.peek.hide();
        let target = self.selected_items().into_iter().next();
        if target.as_ref().is_some_and(FileItem::is_dir) {
            (self.callbacks.on_toast)("悬停可预览文件夹，回车进入".to_string());
            return;
        }
        let mut files = Vec::new();
        let mut start = 0;
        for item in self
            .list_store
            .iter::<FileItem>()
            .flatten()
            .filter(|i| !i.is_dir())
        {
            if target.as_ref() == Some(&item) {
                start = files.len();
            }
            files.push(item.meta());
        }
        if !files.is_empty() {
            (self.callbacks.on_quicklook)(files, start);
        }
    }

    pub fn copy_or_cut(&self, is_cut: bool) {
        let paths = self.selected_paths();
        if paths.is_empty() {
            return;
        }

        if let Some(display) = gdk::Display::default() {
            let clipboard = display.clipboard();
            let gnome_bytes = glib::Bytes::from_owned(encode_gnome_copied_files(&paths, is_cut));
            let uri_bytes = glib::Bytes::from_owned(encode_uri_list(&paths));
            let p1 = gdk::ContentProvider::for_bytes("x-special/gnome-copied-files", &gnome_bytes);
            let p2 = gdk::ContentProvider::for_bytes("text/uri-list", &uri_bytes);
            let union = gdk::ContentProvider::new_union(&[p1, p2]);
            let _ = clipboard.set_content(Some(&union));
        }

        let verb = if is_cut { "已剪切" } else { "已复制" };
        (self.callbacks.on_toast)(format!("{} {} 项", verb, paths.len()));
    }

    pub fn copy_paths_as_text(&self) {
        let mut paths = self.selected_paths();
        if paths.is_empty() {
            paths.push(self.current_dir());
        }
        let text = paths
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join("\n");
        if let Some(display) = gdk::Display::default() {
            display.clipboard().set_text(&text);
        }
        (self.callbacks.on_toast)(if paths.len() == 1 {
            format!("已复制路径：{}", shorten_home(&paths[0]))
        } else {
            format!("已复制 {} 条路径", paths.len())
        });
    }

    pub fn paste(self: &Rc<Self>) {
        self.paste_into(self.current_dir());
    }

    pub fn paste_into(self: &Rc<Self>, dest_dir: PathBuf) {
        let tab_weak = Rc::downgrade(self);

        let clipboard = self.root.clipboard();
        glib::spawn_future_local(async move {
            let result = clipboard
                .read_future(
                    &["x-special/gnome-copied-files", "text/uri-list"],
                    glib::Priority::DEFAULT,
                )
                .await;
            let mut files = None;
            if let Ok((stream, mime)) = result {
                if let Some(text) = read_stream_utf8(&stream).await {
                    files = Some(if mime == "x-special/gnome-copied-files" {
                        parse_gnome_copied_files(&text)
                    } else {
                        (false, parse_uri_list(&text))
                    });
                }
            }
            let Some(tab) = tab_weak.upgrade() else {
                return;
            };
            if let Some((cut, paths)) = files.filter(|(_, paths)| !paths.is_empty()) {
                tab.execute_paste(paths, dest_dir, cut);
            } else {
                (tab.callbacks.on_toast)("剪贴板里没有文件".to_string());
            }
        });
    }

    pub(super) fn execute_paste(
        self: &Rc<Self>,
        paths: Vec<PathBuf>,
        dest_dir: PathBuf,
        is_cut: bool,
    ) {
        let tab_weak = Rc::downgrade(self);
        background(
            move || paste_paths(&paths, &dest_dir, is_cut),
            move |res| {
                let Some(tab) = tab_weak.upgrade() else {
                    return;
                };
                match res {
                    Ok(n) => {
                        let verb = if is_cut { "已移动" } else { "已粘贴" };
                        (tab.callbacks.on_toast)(format!("{} {} 项", verb, n));
                        tab.reload();
                    }
                    Err(e) => {
                        (tab.callbacks.on_toast)(format!("操作部分失败：{}", e));
                        tab.reload();
                    }
                }
            },
        );
    }

    pub fn trash_selected(self: &Rc<Self>) {
        let paths = self.selected_paths();
        if paths.is_empty() {
            return;
        }
        let tab_weak = Rc::downgrade(self);
        background(
            move || trash_paths(&paths),
            move |res| {
                let Some(tab) = tab_weak.upgrade() else {
                    return;
                };
                match res {
                    Ok(n) => {
                        (tab.callbacks.on_toast)(format!("已移入回收站 {} 项", n));
                        tab.reload();
                    }
                    Err(e) => {
                        (tab.callbacks.on_toast)(format!("移入回收站失败：{}", e));
                        tab.reload();
                    }
                }
            },
        );
    }

    pub fn prompt_rename(self: &Rc<Self>, parent_win: Option<&gtk4::Window>) {
        let items = self.selected_items();
        let Some(item) = items.first() else {
            return;
        };
        let src_path = item.path();
        let old_name = item.name();
        let is_dir = item.is_dir();

        let dialog = gtk4::Window::builder()
            .title("重命名")
            .modal(true)
            .resizable(false)
            .default_width(380)
            .build();
        dialog.add_css_class("hfile-window");
        if let Some(w) = parent_win {
            dialog.set_transient_for(Some(w));
        }

        let vbox = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
        vbox.set_margin_top(16);
        vbox.set_margin_bottom(16);
        vbox.set_margin_start(16);
        vbox.set_margin_end(16);

        let label = gtk4::Label::new(Some("输入新名称："));
        label.set_xalign(0.0);
        label.add_css_class("list-name");

        let entry = gtk4::Entry::new();
        entry.add_css_class("glass-entry");
        entry.set_text(&old_name);

        let btn_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        btn_row.set_halign(gtk4::Align::End);
        let cancel_btn = gtk4::Button::with_label("取消");
        cancel_btn.add_css_class("glass-btn");
        let ok_btn = gtk4::Button::with_label("确定");
        ok_btn.add_css_class("glass-btn");
        btn_row.append(&cancel_btn);
        btn_row.append(&ok_btn);

        vbox.append(&label);
        vbox.append(&entry);
        vbox.append(&btn_row);
        dialog.set_child(Some(&vbox));

        let tab_weak = Rc::downgrade(self);
        let do_rename = {
            let dialog = dialog.clone();
            let entry = entry.clone();
            let src_path = src_path.clone();
            move || {
                let new_name = entry.text().to_string();
                if let Some(tab) = tab_weak.upgrade() {
                    match rename_path(&src_path, &new_name) {
                        Ok(_) => {
                            (tab.callbacks.on_toast)(format!("已重命名为 {}", new_name.trim()));
                            tab.reload();
                        }
                        Err(e) => {
                            (tab.callbacks.on_toast)(e);
                        }
                    }
                }
                dialog.close();
            }
        };

        let do_rename_1 = do_rename.clone();
        ok_btn.connect_clicked(move |_| do_rename_1());
        let do_rename_2 = do_rename.clone();
        entry.connect_activate(move |_| do_rename_2());

        let d_cancel = dialog.clone();
        cancel_btn.connect_clicked(move |_| d_cancel.close());

        dialogs::attach_dialog_close_keys(&dialog);

        dialog.present();
        entry.grab_focus();
        // Smart select filename stem (preserve extension for files)
        if !is_dir {
            if let Some(dot) = old_name.rfind('.') {
                if dot > 0 {
                    let char_end = old_name[..dot].chars().count() as i32;
                    entry.select_region(0, char_end);
                } else {
                    entry.select_region(0, -1);
                }
            } else {
                entry.select_region(0, -1);
            }
        } else {
            entry.select_region(0, -1);
        }
    }

    pub fn prompt_new_folder(self: &Rc<Self>, parent_win: Option<&gtk4::Window>) {
        let dir = self.current_dir();
        let dialog = gtk4::Window::builder()
            .title("新建文件夹")
            .modal(true)
            .resizable(false)
            .default_width(360)
            .build();
        dialog.add_css_class("hfile-window");
        if let Some(w) = parent_win {
            dialog.set_transient_for(Some(w));
        }

        let vbox = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
        vbox.set_margin_top(16);
        vbox.set_margin_bottom(16);
        vbox.set_margin_start(16);
        vbox.set_margin_end(16);

        let label = gtk4::Label::new(Some("文件夹名称："));
        label.set_xalign(0.0);
        label.add_css_class("list-name");

        let entry = gtk4::Entry::new();
        entry.add_css_class("glass-entry");
        entry.set_text("新建文件夹");

        let btn_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        btn_row.set_halign(gtk4::Align::End);
        let cancel_btn = gtk4::Button::with_label("取消");
        cancel_btn.add_css_class("glass-btn");
        let ok_btn = gtk4::Button::with_label("创建");
        ok_btn.add_css_class("glass-btn");
        btn_row.append(&cancel_btn);
        btn_row.append(&ok_btn);

        vbox.append(&label);
        vbox.append(&entry);
        vbox.append(&btn_row);
        dialog.set_child(Some(&vbox));

        let tab_weak = Rc::downgrade(self);
        let do_create = {
            let dialog = dialog.clone();
            let entry = entry.clone();
            move || {
                let name = entry.text().to_string();
                if let Some(tab) = tab_weak.upgrade() {
                    match create_folder(&dir, &name) {
                        Ok(_) => {
                            (tab.callbacks.on_toast)(format!("已创建文件夹 {}", name.trim()));
                            tab.reload();
                        }
                        Err(e) => (tab.callbacks.on_toast)(e),
                    }
                }
                dialog.close();
            }
        };

        let c1 = do_create.clone();
        ok_btn.connect_clicked(move |_| c1());
        let c2 = do_create.clone();
        entry.connect_activate(move |_| c2());

        let d_cancel = dialog.clone();
        cancel_btn.connect_clicked(move |_| d_cancel.close());

        dialogs::attach_dialog_close_keys(&dialog);

        dialog.present();
        entry.grab_focus();
        entry.select_region(0, -1);
    }

    pub fn open_terminal_here(&self) {
        self.open_terminal_in(&self.current_dir());
    }

    pub fn open_terminal_in(&self, dir: &Path) {
        let cmd = self.state.config.borrow().terminal_cmd.clone();
        if let Err(e) = open_in_terminal(dir, &cmd) {
            (self.callbacks.on_toast)(e);
        }
    }

    pub fn show_properties(self: &Rc<Self>, parent_win: Option<&gtk4::Window>) {
        let mut paths = self.selected_paths();
        if paths.is_empty() {
            paths.push(self.current_dir());
        }
        self.prompt_properties(paths, parent_win);
    }

    pub fn activate_selected(self: &Rc<Self>) {
        let items = self.selected_items();
        let Some(first) = items.first() else {
            return;
        };
        if first.is_dir() {
            self.navigate_to(first.path(), true);
        } else {
            for item in items {
                if !item.is_dir() {
                    if let Err(e) = open_with_default_app(&item.path()) {
                        (self.callbacks.on_toast)(e);
                    }
                }
            }
        }
    }

    fn update_nav_buttons(&self) {
        self.back_btn
            .set_sensitive(!self.history_back.borrow().is_empty());
        self.fwd_btn
            .set_sensitive(!self.history_fwd.borrow().is_empty());
        self.up_btn
            .set_sensitive(self.current_dir.borrow().parent().is_some());
    }

    fn rebuild_breadcrumbs(self: &Rc<Self>, path: &Path) {
        while let Some(child) = self.crumb_box.first_child() {
            self.crumb_box.remove(&child);
        }

        let home = user_home();
        let mut segments: Vec<(String, PathBuf)> = Vec::new();

        if let Ok(rel) = path.strip_prefix(&home) {
            segments.push(("~".to_string(), home.clone()));
            let mut acc = home;
            for comp in rel.components() {
                acc = acc.join(comp.as_os_str());
                segments.push((comp.as_os_str().to_string_lossy().into_owned(), acc.clone()));
            }
        } else {
            let mut acc = PathBuf::new();
            for comp in path.components() {
                acc.push(comp.as_os_str());
                let label = comp.as_os_str().to_string_lossy().into_owned();
                segments.push((
                    if label.is_empty() {
                        "/".to_string()
                    } else {
                        label
                    },
                    acc.clone(),
                ));
            }
        }

        let len = segments.len();
        for (idx, (label, seg_path)) in segments.into_iter().enumerate() {
            if idx > 0 {
                let sep = gtk4::Label::new(Some("›"));
                sep.add_css_class("crumb-sep");
                self.crumb_box.append(&sep);
            }
            let btn = gtk4::Button::with_label(&label);
            btn.add_css_class("crumb-btn");
            let current = idx + 1 == len;
            if current {
                btn.add_css_class("current");
                btn.set_tooltip_text(Some("快速跳转目录"));
            }
            let tab_weak = Rc::downgrade(self);
            let p_click = seg_path.clone();
            btn.connect_clicked(move |_| {
                if let Some(tab) = tab_weak.upgrade() {
                    if current {
                        tab.open_jump("");
                    } else {
                        tab.navigate_to(p_click.clone(), true);
                    }
                }
            });

            // Middle-click breadcrumb opens in a new tab
            let mid_click = gtk4::GestureClick::new();
            mid_click.set_button(2);
            let cb = Rc::clone(&self.callbacks);
            mid_click.connect_pressed(move |_, _, _, _| {
                (cb.on_open_new_tab)(seg_path.clone());
            });
            btn.add_controller(mid_click);

            self.crumb_box.append(&btn);
        }
    }

    fn wire_events(self: &Rc<Self>, term_btn: &gtk4::Button, empty_page: &gtk4::Box) {
        {
            let tab_weak = Rc::downgrade(self);
            self.back_btn.connect_clicked(move |_| {
                if let Some(tab) = tab_weak.upgrade() {
                    tab.go_back();
                }
            });
        }
        {
            let tab_weak = Rc::downgrade(self);
            self.fwd_btn.connect_clicked(move |_| {
                if let Some(tab) = tab_weak.upgrade() {
                    tab.go_forward();
                }
            });
        }
        {
            let tab_weak = Rc::downgrade(self);
            self.up_btn.connect_clicked(move |_| {
                if let Some(tab) = tab_weak.upgrade() {
                    tab.go_up();
                }
            });
        }
        let tab = self;
        let pressed = gtk4::GestureClick::new();
        pressed.set_propagation_phase(gtk4::PropagationPhase::Capture);
        pressed.set_button(0);
        pressed.connect_pressed(glib::clone!(
            #[weak]
            tab,
            move |_, _, _, _| {
                tab.peek.hide();
                tab.dismiss_jump();
            }
        ));
        self.content_stack.add_controller(pressed);
        self.star.connect_clicked(glib::clone!(
            #[weak]
            tab,
            move |_| tab.toggle_pin()
        ));
        {
            let tab_weak = Rc::downgrade(self);
            term_btn.connect_clicked(move |_| {
                if let Some(tab) = tab_weak.upgrade() {
                    tab.open_terminal_here();
                }
            });
        }
        {
            let tab_weak = Rc::downgrade(self);
            self.search_entry.connect_search_changed(move |entry| {
                if let Some(tab) = tab_weak.upgrade() {
                    tab.filter_text.replace(entry.text().to_string());
                    tab.rebuild_list_model();
                }
            });
        }
        {
            let tab_weak = Rc::downgrade(self);
            let key = gtk4::EventControllerKey::new();
            key.connect_key_pressed(move |_, k, _, _| {
                if k == gdk::Key::Escape {
                    if let Some(tab) = tab_weak.upgrade() {
                        tab.search_entry.set_text("");
                        tab.focus_content();
                    }
                    return glib::Propagation::Stop;
                }
                glib::Propagation::Proceed
            });
            self.search_entry.add_controller(key);
        }
        {
            let cb = Rc::clone(&self.callbacks);
            self.selection.connect_selection_changed(move |_, _, _| {
                (cb.on_status_changed)();
            });
        }

        // Double-click / Enter activation for both views
        {
            let tab_weak = Rc::downgrade(self);
            self.grid_view.connect_activate(move |_, pos| {
                if let Some(tab) = tab_weak.upgrade() {
                    tab.activate_at(pos);
                }
            });
        }
        {
            let tab_weak = Rc::downgrade(self);
            self.list_view.connect_activate(move |_, pos| {
                if let Some(tab) = tab_weak.upgrade() {
                    tab.activate_at(pos);
                }
            });
        }

        // Ctrl + Scroll wheel zooms grid thumbnails smoothly
        {
            let tab_weak = Rc::downgrade(self);
            let scroll =
                gtk4::EventControllerScroll::new(gtk4::EventControllerScrollFlags::VERTICAL);
            scroll.set_propagation_phase(gtk4::PropagationPhase::Capture);
            scroll.connect_scroll(move |ctrl, _dx, dy| {
                if !ctrl
                    .current_event_state()
                    .contains(gdk::ModifierType::CONTROL_MASK)
                {
                    return glib::Propagation::Proceed;
                }
                let Some(tab) = tab_weak.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                let width = tab.grid_view.width() as u32;
                if dy != 0. && grid_zoom::step(&mut tab.state.config.borrow_mut(), width, dy < 0.) {
                    tab.state.save_config();
                    (tab.callbacks.on_thumb_size_changed)();
                }
                glib::Propagation::Stop
            });
            self.grid_scroll.add_controller(scroll);
        }

        // Right-click background context menu on empty area (including empty directories)
        for container in [
            self.grid_scroll.upcast_ref::<gtk4::Widget>(),
            self.list_scroll.upcast_ref::<gtk4::Widget>(),
            empty_page.upcast_ref::<gtk4::Widget>(),
        ] {
            let tab_weak = Rc::downgrade(self);
            let rclick = gtk4::GestureClick::new();
            rclick.set_button(3);
            rclick.connect_pressed(move |gesture, _, x, y| {
                let Some(tab) = tab_weak.upgrade() else {
                    return;
                };
                if let Some(widget) = gesture.widget() {
                    tab.show_context_menu(&widget, x, y, None);
                }
            });
            container.add_controller(rclick);
        }
    }

    fn activate_at(self: &Rc<Self>, pos: u32) {
        if let Some(obj) = self.list_store.item(pos) {
            if let Ok(item) = obj.downcast::<FileItem>() {
                if item.is_dir() {
                    self.navigate_to(item.path(), true);
                } else if let Err(e) = open_with_default_app(&item.path()) {
                    (self.callbacks.on_toast)(e);
                }
            }
        }
    }

    fn setup_grid_factory(self: &Rc<Self>, factory: &gtk4::SignalListItemFactory) {
        let cells_setup = Rc::clone(&self.grid_cells);
        let tab_weak_setup = Rc::downgrade(self);

        factory.connect_setup(move |_, list_item_obj| {
            let Some(list_item) = list_item_obj.downcast_ref::<gtk4::ListItem>() else {
                return;
            };
            let card = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
            card.add_css_class("file-card");

            let thumb_frame = gtk4::Overlay::new();
            thumb_frame.add_css_class("thumb-frame");
            thumb_frame.set_overflow(gtk4::Overflow::Hidden);

            let picture = gtk4::Picture::new();
            picture.set_can_shrink(true);
            picture.set_content_fit(gtk4::ContentFit::Cover);
            picture.set_hexpand(true);
            picture.set_vexpand(true);
            picture.set_visible(false);

            let fallback_icon = gtk4::Image::new();
            fallback_icon.set_halign(gtk4::Align::Center);
            fallback_icon.set_valign(gtk4::Align::Center);
            thumb_frame.set_child(Some(&fallback_icon));
            thumb_frame.add_overlay(&picture);

            let video_badge = gtk4::Label::new(None);
            video_badge.add_css_class("video-badge");
            video_badge.set_halign(gtk4::Align::End);
            video_badge.set_valign(gtk4::Align::End);
            video_badge.set_visible(false);
            thumb_frame.add_overlay(&video_badge);

            let kind_badge = gtk4::Label::new(None);
            kind_badge.add_css_class("kind-badge");
            kind_badge.set_halign(gtk4::Align::End);
            kind_badge.set_valign(gtk4::Align::Start);
            kind_badge.set_visible(false);
            thumb_frame.add_overlay(&kind_badge);

            let scrub_bar = gtk4::ProgressBar::new();
            scrub_bar.add_css_class("scrub-bar");
            scrub_bar.set_halign(gtk4::Align::Fill);
            scrub_bar.set_valign(gtk4::Align::End);
            scrub_bar.set_visible(false);
            thumb_frame.add_overlay(&scrub_bar);

            let name_label = gtk4::Label::new(None);
            name_label.add_css_class("card-name");
            name_label.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
            name_label.set_single_line_mode(true);
            // The thumbnail sets the column width. The label fills it without widening it.
            name_label.set_max_width_chars(1);
            card.set_has_tooltip(true);
            card.connect_query_tooltip(glib::clone!(
                #[weak]
                name_label,
                #[upgrade_or]
                false,
                move |_, _, _, _, tooltip| {
                    if !name_label.layout().is_ellipsized() {
                        return false;
                    }
                    tooltip.set_text(Some(&name_label.text()));
                    true
                }
            ));

            card.append(&thumb_frame);
            card.append(&name_label);

            let cell = Rc::new(RefCell::new(GridCell {
                thumb_frame,
                picture,
                fallback_icon,
                video_badge,
                kind_badge,
                scrub_bar,
                name_label,
                bound_item: None,
                thumb_signal: None,
                thumb_request: None,
                hover_cancel: None,
                hover_timer: None,
                strip_timer: None,
                strip_frames: Vec::new(),
                strip_idx: 0,
            }));

            // Video strips and folder peeks share the same card enter/leave events.
            let motion = gtk4::EventControllerMotion::new();
            if let Some(tab) = tab_weak_setup.upgrade() {
                tab.watch_folder(&motion, list_item);
            }
            {
                let cell_enter = Rc::downgrade(&cell);
                let tab_weak = tab_weak_setup.clone();
                motion.connect_enter(move |_, _, _| {
                    let Some(tab) = tab_weak.upgrade() else {
                        return;
                    };
                    if let Some(cell) = cell_enter.upgrade() {
                        start_video_hover_preview(&tab, &cell);
                    }
                });
            }
            {
                let cell_leave = Rc::downgrade(&cell);
                motion.connect_leave(move |_| {
                    if let Some(cell) = cell_leave.upgrade() {
                        cell.borrow_mut().stop_hover();
                    }
                });
            }
            card.add_controller(motion);

            // Middle-click folder card -> open in new tab
            let mid = gtk4::GestureClick::new();
            mid.set_button(2);
            {
                let cell_mid = Rc::downgrade(&cell);
                let tab_weak = tab_weak_setup.clone();
                mid.connect_pressed(move |_, _, _, _| {
                    let item = cell_mid
                        .upgrade()
                        .and_then(|c| c.borrow().bound_item.clone());
                    if let (Some(tab), Some(item)) = (tab_weak.upgrade(), item) {
                        if item.is_dir() {
                            (tab.callbacks.on_open_new_tab)(item.path());
                        }
                    }
                });
            }
            card.add_controller(mid);

            // Right-click item card -> select item & show context menu
            let rclick = gtk4::GestureClick::new();
            rclick.set_button(3);
            {
                let cell_r = Rc::downgrade(&cell);
                let tab_weak = tab_weak_setup.clone();
                let list_item_weak = list_item.downgrade();
                rclick.connect_pressed(move |gesture, _, x, y| {
                    gesture.set_state(gtk4::EventSequenceState::Claimed);
                    let Some(tab) = tab_weak.upgrade() else {
                        return;
                    };
                    if let Some(li) = list_item_weak.upgrade() {
                        let pos = li.position();
                        if !tab.selection.is_selected(pos) {
                            tab.selection.select_item(pos, true);
                        }
                    }
                    let item = cell_r.upgrade().and_then(|c| c.borrow().bound_item.clone());
                    tab.show_context_menu(&gesture.widget().unwrap(), x, y, item);
                });
            }
            card.add_controller(rclick);

            list_item.set_child(Some(&card));
            let ptr_key = list_item.as_ptr() as usize;
            cells_setup.borrow_mut().insert(ptr_key, cell);
        });

        let cells_bind = Rc::clone(&self.grid_cells);
        let tab_weak_bind = Rc::downgrade(self);
        factory.connect_bind(move |_, list_item_obj| {
            let Some(list_item) = list_item_obj.downcast_ref::<gtk4::ListItem>() else {
                return;
            };
            let Some(tab) = tab_weak_bind.upgrade() else {
                return;
            };
            let Some(item) = list_item.item().and_downcast::<FileItem>() else {
                return;
            };
            let ptr_key = list_item.as_ptr() as usize;
            let Some(cell_rc) = cells_bind.borrow().get(&ptr_key).cloned() else {
                return;
            };

            let mut cell = cell_rc.borrow_mut();
            cell.unbind();
            tab.viewport_dirty.set(true);
            cell.apply_grid_layout(tab.grid_layout.get());

            cell.name_label.set_label(&item.name());

            if item.is_dir() {
                cell.thumb_frame.add_css_class("folder-frame");
                cell.fallback_icon.set_icon_name(Some("folder-symbolic"));
                cell.fallback_icon.add_css_class("folder-glyph");
                cell.fallback_icon.remove_css_class("file-glyph");
            } else {
                cell.thumb_frame.remove_css_class("folder-frame");
                cell.fallback_icon
                    .set_icon_name(Some(item.kind().icon_name()));
                cell.fallback_icon.remove_css_class("folder-glyph");
                cell.fallback_icon.add_css_class("file-glyph");
            }
            cell.refresh_visual(&item);

            let cell_weak = Rc::downgrade(&cell_rc);
            let sig = item.connect_local("thumb-updated", false, move |vals| {
                let Some(c_rc) = cell_weak.upgrade() else {
                    return None;
                };
                if let Ok(updated_item) = vals[0].get::<FileItem>() {
                    c_rc.borrow().refresh_visual(&updated_item);
                }
                None
            });
            cell.bound_item = Some(item.clone());
            cell.thumb_signal = Some(sig);
        });

        let cells_unbind = Rc::clone(&self.grid_cells);
        factory.connect_unbind(move |_, list_item_obj| {
            let Some(list_item) = list_item_obj.downcast_ref::<gtk4::ListItem>() else {
                return;
            };
            let ptr_key = list_item.as_ptr() as usize;
            if let Some(cell_rc) = cells_unbind.borrow().get(&ptr_key) {
                cell_rc.borrow_mut().unbind();
            }
        });

        let cells_teardown = Rc::clone(&self.grid_cells);
        factory.connect_teardown(move |_, list_item_obj| {
            let Some(list_item) = list_item_obj.downcast_ref::<gtk4::ListItem>() else {
                return;
            };
            let ptr_key = list_item.as_ptr() as usize;
            if let Some(cell_rc) = cells_teardown.borrow_mut().remove(&ptr_key) {
                cell_rc.borrow_mut().unbind();
            }
        });
    }

    fn setup_list_factory(self: &Rc<Self>, factory: &gtk4::SignalListItemFactory) {
        let cells_setup = Rc::clone(&self.list_cells);
        let tab_weak_setup = Rc::downgrade(self);

        factory.connect_setup(move |_, list_item_obj| {
            let Some(list_item) = list_item_obj.downcast_ref::<gtk4::ListItem>() else {
                return;
            };
            let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
            row.set_valign(gtk4::Align::Center);

            let thumb_box = gtk4::Overlay::new();
            thumb_box.set_hexpand(false);
            thumb_box.add_css_class("list-thumb");
            thumb_box.set_size_request(34, 34);
            thumb_box.set_overflow(gtk4::Overflow::Hidden);

            let picture = gtk4::Picture::new();
            picture.set_size_request(34, 34);
            picture.set_content_fit(gtk4::ContentFit::Cover);
            picture.set_visible(false);

            let fallback_icon = gtk4::Image::new();
            fallback_icon.set_pixel_size(20);
            fallback_icon.set_hexpand(true);
            fallback_icon.set_halign(gtk4::Align::Center);
            fallback_icon.set_valign(gtk4::Align::Center);

            thumb_box.set_child(Some(&fallback_icon));
            thumb_box.add_overlay(&picture);

            let name_label = gtk4::Label::new(None);
            name_label.add_css_class("list-name");
            name_label.set_xalign(0.0);
            name_label.set_hexpand(true);
            name_label.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);

            let kind_label = gtk4::Label::new(None);
            kind_label.add_css_class("list-col");
            kind_label.set_width_chars(9);
            kind_label.set_xalign(1.0);

            let size_label = gtk4::Label::new(None);
            size_label.add_css_class("list-col");
            size_label.set_width_chars(10);
            size_label.set_xalign(1.0);

            let mtime_label = gtk4::Label::new(None);
            mtime_label.add_css_class("list-col");
            mtime_label.set_width_chars(17);
            mtime_label.set_xalign(1.0);

            row.append(&thumb_box);
            row.append(&name_label);
            row.append(&kind_label);
            row.append(&size_label);
            row.append(&mtime_label);

            let cell = Rc::new(RefCell::new(ListCell {
                picture,
                fallback_icon,
                name_label,
                kind_label,
                size_label,
                mtime_label,
                bound_item: None,
                thumb_signal: None,
                thumb_request: None,
            }));

            let rclick = gtk4::GestureClick::new();
            rclick.set_button(3);
            {
                let cell_r = Rc::downgrade(&cell);
                let tab_weak = tab_weak_setup.clone();
                let list_item_weak = list_item.downgrade();
                rclick.connect_pressed(move |gesture, _, x, y| {
                    gesture.set_state(gtk4::EventSequenceState::Claimed);
                    let Some(tab) = tab_weak.upgrade() else {
                        return;
                    };
                    if let Some(li) = list_item_weak.upgrade() {
                        let pos = li.position();
                        if !tab.selection.is_selected(pos) {
                            tab.selection.select_item(pos, true);
                        }
                    }
                    let item = cell_r.upgrade().and_then(|c| c.borrow().bound_item.clone());
                    tab.show_context_menu(&gesture.widget().unwrap(), x, y, item);
                });
            }
            row.add_controller(rclick);
            let motion = gtk4::EventControllerMotion::new();
            if let Some(tab) = tab_weak_setup.upgrade() {
                tab.watch_folder(&motion, list_item);
            }
            row.add_controller(motion);
            let mid = gtk4::GestureClick::new();
            mid.set_button(2);
            let li = list_item.downgrade();
            let tab = tab_weak_setup.clone();
            mid.connect_pressed(move |_, _, _, _| {
                let item = li
                    .upgrade()
                    .and_then(|li| li.item())
                    .and_downcast::<FileItem>();
                if let (Some(tab), Some(item)) = (tab.upgrade(), item.filter(FileItem::is_dir)) {
                    (tab.callbacks.on_open_new_tab)(item.path());
                }
            });
            row.add_controller(mid);

            list_item.set_child(Some(&row));
            cells_setup
                .borrow_mut()
                .insert(list_item.as_ptr() as usize, cell);
        });

        let cells_bind = Rc::clone(&self.list_cells);
        let dirty = self.viewport_dirty.clone();
        factory.connect_bind(move |_, list_item_obj| {
            let Some(list_item) = list_item_obj.downcast_ref::<gtk4::ListItem>() else {
                return;
            };
            let Some(item) = list_item.item().and_downcast::<FileItem>() else {
                return;
            };
            let ptr_key = list_item.as_ptr() as usize;
            let Some(cell_rc) = cells_bind.borrow().get(&ptr_key).cloned() else {
                return;
            };

            let mut cell = cell_rc.borrow_mut();
            cell.unbind();
            dirty.set(true);
            cell.name_label.set_label(&item.name());
            cell.kind_label.set_label(item.kind().label());
            let size = if item.is_dir() {
                "-".to_string()
            } else {
                format_size(item.size())
            };
            cell.size_label.set_label(&size);
            cell.mtime_label.set_label(&format_mtime(item.mtime_secs()));
            cell.fallback_icon
                .set_icon_name(Some(item.kind().icon_name()));
            if item.is_dir() {
                cell.fallback_icon.add_css_class("folder-glyph");
                cell.fallback_icon.remove_css_class("file-glyph");
            } else {
                cell.fallback_icon.remove_css_class("folder-glyph");
                cell.fallback_icon.add_css_class("file-glyph");
            }
            cell.refresh_visual(&item);

            let cell_weak = Rc::downgrade(&cell_rc);
            let sig = item.connect_local("thumb-updated", false, move |vals| {
                let Some(c_rc) = cell_weak.upgrade() else {
                    return None;
                };
                if let Ok(updated) = vals[0].get::<FileItem>() {
                    c_rc.borrow().refresh_visual(&updated);
                }
                None
            });
            cell.bound_item = Some(item.clone());
            cell.thumb_signal = Some(sig);
        });

        let cells_unbind = Rc::clone(&self.list_cells);
        factory.connect_unbind(move |_, list_item_obj| {
            let Some(list_item) = list_item_obj.downcast_ref::<gtk4::ListItem>() else {
                return;
            };
            if let Some(cell_rc) = cells_unbind.borrow().get(&(list_item.as_ptr() as usize)) {
                cell_rc.borrow_mut().unbind();
            }
        });

        let cells_teardown = Rc::clone(&self.list_cells);
        factory.connect_teardown(move |_, list_item_obj| {
            let Some(list_item) = list_item_obj.downcast_ref::<gtk4::ListItem>() else {
                return;
            };
            if let Some(cell_rc) = cells_teardown
                .borrow_mut()
                .remove(&(list_item.as_ptr() as usize))
            {
                cell_rc.borrow_mut().unbind();
            }
        });
    }

    // GTK 4.14 binds up to hundreds of offscreen cells. Only schedule work
    // after allocation, when a bound cell actually intersects its viewport.
    fn watch_viewport(self: &Rc<Self>) {
        // Coalesce scroll, allocation and bind events. Video playback and CSS
        // animations also paint frames, but don't change which cells are visible.
        for scroll in [&self.grid_scroll, &self.list_scroll] {
            for adjustment in [scroll.hadjustment(), scroll.vadjustment()] {
                let dirty = self.viewport_dirty.clone();
                adjustment.connect_changed(move |_| dirty.set(true));
                let dirty = self.viewport_dirty.clone();
                let tab = Rc::downgrade(self);
                adjustment.connect_value_changed(move |_| {
                    dirty.set(true);
                    if let Some(tab) = tab.upgrade() {
                        tab.peek.hide();
                    }
                });
            }
        }
        let handler = Rc::new(RefCell::new(None));
        let on_map = handler.clone();
        let tab = Rc::downgrade(self);
        let dirty = self.viewport_dirty.clone();
        self.root.connect_map(move |root| {
            let clock = root.frame_clock().unwrap();
            let weak = tab.clone();
            let dirty = dirty.clone();
            dirty.set(true);
            let id = clock.connect_after_paint(move |_| {
                if let Some(tab) = weak.upgrade() {
                    if dirty.replace(false) {
                        tab.update_viewport();
                    }
                    tab.update_peek_viewport();
                }
            });
            on_map.replace(Some((clock, id)));
        });
        let tab = Rc::downgrade(self);
        self.root.connect_unmap(move |_| {
            if let Some((clock, id)) = handler.take() {
                clock.disconnect(id);
            }
            if let Some(tab) = tab.upgrade() {
                tab.peek.hide();
                tab.dismiss_jump();
                for cell in tab.grid_cells.borrow().values() {
                    cell.borrow_mut().stop_hover();
                }
                tab.update_viewport();
            }
        });
    }

    fn update_viewport(&self) {
        if self.grid_view.is_mapped() && self.apply_grid_zoom() {
            // Resize changes allocations. Wait for the new frame before requesting textures.
            return;
        }
        let mut requests = Vec::new();
        let mut check = |label: &gtk4::Label,
                         picture: &gtk4::Picture,
                         scroll: &gtk4::ScrolledWindow,
                         item: &Option<FileItem>,
                         request: &mut Option<ThumbRequest>,
                         frame: Option<&gtk4::Overlay>| {
            let Some(item) = item.as_ref().filter(|i| i.supports_thumb()) else {
                return;
            };
            let visible = self.root.is_mapped()
                && label.is_mapped()
                && label
                    .parent()
                    .and_then(|w| w.compute_bounds(scroll))
                    .is_some_and(|r| {
                        r.height() > 0. && r.y() < scroll.height() as f32 && r.y() + r.height() > 0.
                    });
            if !visible {
                if request.take().is_some() {
                    picture.set_paintable(gdk::Paintable::NONE);
                }
                return;
            }
            let base = crate::thumb::THUMB_MAX_EDGE;
            let edge = frame.map_or(base, |f| {
                let pixels = (f.width() * f.scale_factor()).max(1) as u32;
                pixels.div_ceil(base) * base
            });
            if request.as_ref().is_none_or(|r| r.edge != edge) {
                // Cancel stale sizes, but leave the previous picture in place until the upgrade arrives.
                let cancel = Arc::new(AtomicBool::new(false));
                *request = Some(ThumbRequest {
                    edge,
                    cancel: cancel.clone(),
                });
                requests.push((item.clone(), cancel, edge));
            }
        };
        for c in self.grid_cells.borrow().values() {
            let cell = &mut *c.borrow_mut();
            check(
                &cell.name_label,
                &cell.picture,
                &self.grid_scroll,
                &cell.bound_item,
                &mut cell.thumb_request,
                Some(&cell.thumb_frame),
            );
        }
        for c in self.list_cells.borrow().values() {
            let cell = &mut *c.borrow_mut();
            check(
                &cell.name_label,
                &cell.picture,
                &self.list_scroll,
                &cell.bound_item,
                &mut cell.thumb_request,
                None,
            );
        }
        // A synchronous memory hit emits thumb-updated, so release all cell borrows first.
        for (item, cancel, edge) in requests {
            self.request_thumbnail_for_item(&item, cancel, edge);
        }
    }

    fn request_thumbnail_for_item(
        &self,
        item: &FileItem,
        cancelled: Arc<AtomicBool>,
        max_edge: u32,
    ) {
        let mut key = item.cache_key();
        if max_edge > crate::thumb::THUMB_MAX_EDGE {
            key = format!("{key}-{max_edge}");
        }
        if let Some((tex, dur)) = self.state.mem_cache.borrow_mut().get_thumb(&key) {
            item.set_thumb(tex, dur);
            return;
        }

        // SVG loaded directly via GDK (fast vector rasterization)
        if MediaKind::is_svg(&item.ext_lower()) {
            if let Ok(tex) = gdk::Texture::from_filename(&item.path()) {
                self.state
                    .mem_cache
                    .borrow_mut()
                    .insert_thumb(key, tex.clone(), 0);
                item.set_thumb(tex, 0);
            }
            return;
        }

        let item_weak = item.downgrade();
        let state_weak = Rc::downgrade(&self.state);
        let generation = self.scan_gen.load(Ordering::Relaxed);
        let scan_gen = self.scan_gen.clone();
        let check = cancelled.clone();

        self.state.thumb_engine.submit_thumb(
            item.path(),
            item.ext_lower(),
            key,
            max_edge,
            self.scan_gen.clone(),
            Arc::clone(&cancelled),
            worker_reply(move |decoded: crate::thumb::DecodedThumb| {
                if check.load(Ordering::Relaxed) || scan_gen.load(Ordering::Relaxed) != generation {
                    return;
                }
                let Some(state) = state_weak.upgrade() else {
                    return;
                };
                let tex = rgba_to_texture(decoded.width, decoded.height, decoded.rgba);
                state.mem_cache.borrow_mut().insert_thumb(
                    decoded.cache_key,
                    tex.clone(),
                    decoded.duration_ms,
                );
                if let Some(item) = item_weak.upgrade() {
                    item.set_thumb(tex, decoded.duration_ms);
                }
            }),
        );
    }

    fn show_context_menu(
        self: &Rc<Self>,
        anchor: &gtk4::Widget,
        x: f64,
        y: f64,
        clicked_item: Option<FileItem>,
    ) {
        let old = self.context_popover.take();
        if let Some(old) = old {
            old.popdown();
        }

        let pop = gtk4::Popover::new();
        pop.add_css_class("glass-popover");
        pop.add_css_class("context-menu");
        pop.set_has_arrow(false);
        let (parent, px, py) = anchor
            .compute_point(&self.root, &gtk4::graphene::Point::new(x as f32, y as f32))
            .map(|pt| {
                (
                    self.root.upcast_ref::<gtk4::Widget>(),
                    pt.x().round() as i32,
                    pt.y().round() as i32,
                )
            })
            .unwrap_or((anchor, x.round() as i32, y.round() as i32));
        pop.set_parent(parent);
        pop.set_pointing_to(Some(&gdk::Rectangle::new(px, py, 1, 1)));

        let menu = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        menu.set_width_request(206);

        let add_item = |label: &str, shortcut: Option<&str>, danger: bool, f: Box<dyn Fn()>| {
            let btn = gtk4::Button::new();
            btn.add_css_class("crumb-btn");
            btn.add_css_class("menu-item");
            if danger {
                btn.add_css_class("danger-item");
            }
            let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 14);
            let lbl = gtk4::Label::new(Some(label));
            lbl.set_xalign(0.0);
            lbl.set_hexpand(true);
            row.append(&lbl);
            if let Some(sc) = shortcut {
                let sc_lbl = gtk4::Label::new(Some(sc));
                sc_lbl.add_css_class("menu-shortcut");
                row.append(&sc_lbl);
            }
            btn.set_child(Some(&row));
            let pop_c = pop.downgrade();
            btn.connect_clicked(move |_| {
                if let Some(pop) = pop_c.upgrade() {
                    pop.popdown();
                }
                f();
            });
            menu.append(&btn);
        };

        let add_sep = || {
            let sep = gtk4::Separator::new(gtk4::Orientation::Horizontal);
            sep.add_css_class("menu-sep");
            menu.append(&sep);
        };

        if let Some(item) = clicked_item {
            let selected = self.selected_items();
            let sel_count = selected.len();
            let all_archives = !selected.is_empty()
                && selected
                    .iter()
                    .all(|i| !i.is_dir() && is_extractable(&i.path()));

            let tab_c = Rc::clone(self);
            add_item(
                "打开",
                None,
                false,
                Box::new(move || tab_c.activate_selected()),
            );

            if sel_count == 1 && !item.is_dir() {
                let tab_c = Rc::clone(self);
                let p = item.path();
                let win = self.window();
                add_item(
                    "打开方式…",
                    None,
                    false,
                    Box::new(move || tab_c.prompt_open_with(p.clone(), win.as_ref())),
                );

                let tab_c = Rc::clone(self);
                add_item(
                    "极速预览",
                    Some("Space"),
                    false,
                    Box::new(move || tab_c.trigger_quicklook()),
                );
            } else if sel_count == 1 && item.is_dir() {
                let cb = Rc::clone(&self.callbacks);
                let p = item.path();
                add_item(
                    "在新标签页打开",
                    None,
                    false,
                    Box::new(move || (cb.on_open_new_tab)(p.clone())),
                );

                let tab_c = Rc::clone(self);
                let p = item.path();
                add_item(
                    "在新窗口打开",
                    None,
                    false,
                    Box::new(move || {
                        if let Err(e) = open_new_window(&p) {
                            (tab_c.callbacks.on_toast)(e);
                        }
                    }),
                );

                let cb = self.callbacks.clone();
                let path = item.path();
                let pinned = self.state.config.borrow().pinned_paths.contains(&path);
                add_item(
                    if pinned {
                        "取消收藏"
                    } else {
                        "收藏文件夹"
                    },
                    None,
                    false,
                    Box::new(move || (cb.on_pin)(path.clone(), !pinned)),
                );

                let tab_c = Rc::clone(self);
                let p = item.path();
                add_item(
                    "在此处打开终端",
                    None,
                    false,
                    Box::new(move || tab_c.open_terminal_in(&p)),
                );
            }

            if all_archives {
                add_sep();
                let tab_c = Rc::clone(self);
                add_item(
                    "解压到此处",
                    None,
                    false,
                    Box::new(move || tab_c.extract_selected_here()),
                );

                let tab_c = Rc::clone(self);
                let win = self.window();
                add_item(
                    "解压到…",
                    None,
                    false,
                    Box::new(move || tab_c.prompt_extract_to(win.as_ref())),
                );
            }

            add_sep();
            let tab_c = Rc::clone(self);
            add_item(
                "剪切",
                Some("Ctrl+X"),
                false,
                Box::new(move || tab_c.copy_or_cut(true)),
            );

            let tab_c = Rc::clone(self);
            add_item(
                "复制",
                Some("Ctrl+C"),
                false,
                Box::new(move || tab_c.copy_or_cut(false)),
            );

            if sel_count == 1 && item.is_dir() {
                let tab_c = Rc::clone(self);
                let p = item.path();
                add_item(
                    "粘贴到文件夹",
                    None,
                    false,
                    Box::new(move || tab_c.paste_into(p.clone())),
                );
            }

            let tab_c = Rc::clone(self);
            let win = self.window();
            add_item(
                "移动到…",
                None,
                false,
                Box::new(move || tab_c.prompt_copy_or_move_to(true, win.as_ref())),
            );

            let tab_c = Rc::clone(self);
            let win = self.window();
            add_item(
                "复制到…",
                None,
                false,
                Box::new(move || tab_c.prompt_copy_or_move_to(false, win.as_ref())),
            );

            let tab_c = Rc::clone(self);
            add_item(
                "复制路径",
                Some("Ctrl+Shift+C"),
                false,
                Box::new(move || tab_c.copy_paths_as_text()),
            );

            add_sep();
            if sel_count == 1 {
                let tab_c = Rc::clone(self);
                let win = self.window();
                add_item(
                    "重命名",
                    Some("F2"),
                    false,
                    Box::new(move || tab_c.prompt_rename(win.as_ref())),
                );
            }

            let tab_c = Rc::clone(self);
            let win = self.window();
            add_item(
                "压缩…",
                None,
                false,
                Box::new(move || tab_c.prompt_compress(win.as_ref())),
            );

            let tab_c = Rc::clone(self);
            add_item(
                "移入回收站",
                Some("Del"),
                false,
                Box::new(move || tab_c.trash_selected()),
            );

            let tab_c = Rc::clone(self);
            let win = self.window();
            add_item(
                "永久删除",
                Some("Shift+Del"),
                true,
                Box::new(move || tab_c.prompt_delete_permanently(win.as_ref())),
            );

            add_sep();
            let tab_c = Rc::clone(self);
            let win = self.window();
            add_item(
                "属性",
                Some("Alt+Enter"),
                false,
                Box::new(move || tab_c.show_properties(win.as_ref())),
            );
        } else {
            self.selection.unselect_all();

            let tab_c = Rc::clone(self);
            let win = self.window();
            add_item(
                "新建文件夹",
                Some("Ctrl+Shift+N"),
                false,
                Box::new(move || tab_c.prompt_new_folder(win.as_ref())),
            );

            let tab_c = Rc::clone(self);
            let win = self.window();
            add_item(
                "新建文档",
                None,
                false,
                Box::new(move || tab_c.prompt_new_file(win.as_ref())),
            );

            add_sep();
            let tab_c = Rc::clone(self);
            add_item(
                "粘贴",
                Some("Ctrl+V"),
                false,
                Box::new(move || tab_c.paste()),
            );

            if self.list_store.n_items() > 0 {
                let tab_c = Rc::clone(self);
                add_item(
                    "全选",
                    Some("Ctrl+A"),
                    false,
                    Box::new(move || tab_c.select_all()),
                );
            }

            add_sep();
            let tab_c = Rc::clone(self);
            add_item(
                "在终端中打开",
                Some("F4"),
                false,
                Box::new(move || tab_c.open_terminal_here()),
            );

            let tab_c = Rc::clone(self);
            add_item(
                "复制当前路径",
                Some("Ctrl+Shift+C"),
                false,
                Box::new(move || tab_c.copy_paths_as_text()),
            );

            let tab_c = Rc::clone(self);
            add_item("刷新", Some("F5"), false, Box::new(move || tab_c.reload()));

            add_sep();
            let tab_c = Rc::clone(self);
            let win = self.window();
            let cur_dir = self.current_dir();
            add_item(
                "属性",
                Some("Alt+Enter"),
                false,
                Box::new(move || tab_c.prompt_properties(vec![cur_dir.clone()], win.as_ref())),
            );
        }

        pop.set_child(Some(&menu));
        let tab_weak = Rc::downgrade(self);
        pop.connect_closed(move |p| {
            p.unparent();
            if let Some(tab) = tab_weak.upgrade() {
                if tab.context_popover.borrow().as_ref() == Some(p) {
                    tab.context_popover.take();
                }
            }
        });
        pop.popup();
        self.context_popover.replace(Some(pop));
    }
}

fn start_video_hover_preview(tab: &Rc<TabView>, cell_rc: &Rc<RefCell<GridCell>>) {
    let item = {
        let mut cell = cell_rc.borrow_mut();
        cell.stop_hover();
        match &cell.bound_item {
            Some(i) if i.kind() == MediaKind::Video => i.clone(),
            _ => return,
        }
    };

    let cell_weak = Rc::downgrade(cell_rc);
    let tab_weak = Rc::downgrade(tab);
    let expected_key = item.cache_key();

    // Dwell 180ms before triggering strip extraction/playback so rapid mouse sweeps cost 0 CPU
    let timer = glib::timeout_add_local_once(Duration::from_millis(180), move || {
        let (Some(tab), Some(cell_rc)) = (tab_weak.upgrade(), cell_weak.upgrade()) else {
            return;
        };
        {
            let mut cell = cell_rc.borrow_mut();
            cell.hover_timer = None;
            if cell
                .bound_item
                .as_ref()
                .map(|i| i.cache_key() != expected_key)
                .unwrap_or(true)
            {
                return;
            }
        }

        if let Some(frames) = tab.state.mem_cache.borrow_mut().get_strip(&expected_key) {
            begin_strip_playback(&cell_rc, frames);
            return;
        }

        let cancel = Arc::new(crate::thumb::HoverCancel::default());
        cell_rc.borrow_mut().hover_cancel = Some(Arc::clone(&cancel));

        let cell_weak2 = Rc::downgrade(&cell_rc);
        let state_weak = Rc::downgrade(&tab.state);
        let key_check = expected_key.clone();

        tab.state.thumb_engine.submit_video_strip(
            item.path(),
            item.size(),
            item.mtime_secs(),
            item.mtime_nanos(),
            item.duration_ms(),
            cancel.clone(),
            worker_reply(move |decoded: crate::thumb::DecodedStrip| {
                if cancel.cancelled() {
                    return;
                }
                let Some(state) = state_weak.upgrade() else {
                    return;
                };
                let textures: Vec<gdk::Texture> = decoded
                    .frames
                    .into_iter()
                    .map(|f| rgba_to_texture(f.width, f.height, f.rgba))
                    .collect();
                if textures.is_empty() {
                    return;
                }
                state
                    .mem_cache
                    .borrow_mut()
                    .insert_strip(decoded.cache_key, textures.clone());

                if let Some(cell_rc) = cell_weak2.upgrade() {
                    let still_same = cell_rc
                        .borrow()
                        .bound_item
                        .as_ref()
                        .map(|i| i.cache_key() == key_check)
                        .unwrap_or(false);
                    if still_same {
                        begin_strip_playback(&cell_rc, textures);
                    }
                }
            }),
        );
    });

    cell_rc.borrow_mut().hover_timer = Some(timer);
}

fn begin_strip_playback(cell_rc: &Rc<RefCell<GridCell>>, frames: Vec<gdk::Texture>) {
    if frames.is_empty() {
        return;
    }
    {
        let mut cell = cell_rc.borrow_mut();
        if let Some(old) = cell.strip_timer.take() {
            old.remove();
        }
        cell.strip_frames = frames;
        cell.strip_idx = 0;
        cell.picture.set_paintable(Some(&cell.strip_frames[0]));
        cell.picture.set_visible(true);
        cell.fallback_icon.set_visible(false);
        cell.scrub_bar
            .set_fraction(1.0 / (cell.strip_frames.len() as f64));
        cell.scrub_bar.set_visible(true);
    }

    let cell_weak: Weak<RefCell<GridCell>> = Rc::downgrade(cell_rc);
    let timer = glib::timeout_add_local(Duration::from_millis(420), move || {
        let Some(c_rc) = cell_weak.upgrade() else {
            return glib::ControlFlow::Break;
        };
        let mut cell = c_rc.borrow_mut();
        if cell.strip_frames.is_empty() {
            return glib::ControlFlow::Break;
        }
        cell.strip_idx = (cell.strip_idx + 1) % cell.strip_frames.len();
        let tex = cell.strip_frames[cell.strip_idx].clone();
        let frac = ((cell.strip_idx + 1) as f64) / (cell.strip_frames.len() as f64);
        cell.picture.set_paintable(Some(&tex));
        cell.scrub_bar.set_fraction(frac);
        glib::ControlFlow::Continue
    });
    cell_rc.borrow_mut().strip_timer = Some(timer);
}

async fn read_stream_utf8(stream: &gio::InputStream) -> Option<String> {
    let mut out = Vec::new();
    loop {
        let bytes = stream
            .read_bytes_future(65536, glib::Priority::DEFAULT)
            .await
            .ok()?;
        if bytes.is_empty() {
            break;
        }
        out.extend_from_slice(&bytes);
    }
    String::from_utf8(out).ok()
}
