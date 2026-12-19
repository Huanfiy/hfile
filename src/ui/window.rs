mod help;
mod strip;
mod workspace;

use super::{
    quicklook::QuickLook,
    tab::{TabCallbacks, TabView},
    AppState,
};
use crate::{
    config::{Config, SortBy, Theme, ViewMode},
    fs_ops::format_size,
    session::{Owner, TabSnapshot},
    tab_groups::{self, Group, Slot},
    thumb,
};
use gtk4::{
    self as gtk, gdk, glib,
    prelude::*,
    Orientation::{Horizontal, Vertical},
};
use std::{
    cell::{Cell, OnceCell, RefCell},
    path::PathBuf,
    rc::Rc,
    time::Duration,
};

enum PageState {
    Bookmark,
    Pending(TabSnapshot),
    Loaded(Rc<TabView>),
}

struct Page {
    id: u64,
    state: PageState,
    pin: Option<PathBuf>,
    group: Option<Rc<Group>>,
    last_active: Cell<i64>,
    pill: gtk::Box,
    label: gtk::Label,
    action: gtk::Button,
}

impl Page {
    fn tab(&self) -> Option<&Rc<TabView>> {
        match &self.state {
            PageState::Loaded(tab) => Some(tab),
            _ => None,
        }
    }

    fn is_open(&self) -> bool {
        !matches!(self.state, PageState::Bookmark)
    }

    fn display_path(&self) -> PathBuf {
        if let Some(root) = &self.pin {
            return root.clone();
        }
        match &self.state {
            PageState::Pending(saved) => saved.path.clone(),
            PageState::Loaded(tab) => tab.current_dir(),
            PageState::Bookmark => unreachable!("a bookmark always has a pin"),
        }
    }

    fn update(&self) {
        let path = self.display_path();
        if self.pin.is_some() {
            self.action.set_icon_name("starred-symbolic");
            self.action.set_tooltip_text(Some("取消收藏"));
            self.action.add_css_class("starred");
        } else {
            self.action.set_icon_name("window-close-symbolic");
            self.action.set_tooltip_text(Some("关闭标签 (Ctrl+W)"));
            self.action.remove_css_class("starred");
        }
        self.label.set_label(&TabView::folder_title(&path));
        self.pill.set_tooltip_text(Some(&path.to_string_lossy()));
    }
}

struct Browser {
    window: glib::WeakRef<gtk::ApplicationWindow>,
    state: Rc<AppState>,
    strip: gtk::Box,
    grouping: strip::Grouping,
    pages: RefCell<Vec<Page>>,
    workspace: workspace::Workspace,
    active: Cell<u64>,
    serial: Cell<u64>,
    stack: gtk::Stack,
    overlay: gtk::Overlay,
    preview: OnceCell<Rc<QuickLook>>,
    help: help::Help,
    status: gtk::Label,
    toast: gtk::Label,
    toast_timer: RefCell<Option<glib::SourceId>>,
}

pub fn present(app: &gtk::Application, state: Rc<AppState>, dir: PathBuf, owner: Option<Owner>) {
    let cfg = state.config.borrow().clone();
    let window = gtk::ApplicationWindow::builder()
        .application(app)
        .title("hfile")
        .default_width(cfg.window_width)
        .default_height(cfg.window_height)
        .build();
    window.add_css_class("hfile-window");
    let header = gtk::HeaderBar::new();
    header.add_css_class("hfile-header");
    let strip = gtk::Box::new(Horizontal, 5);
    strip.add_css_class("tab-strip");
    let scroll = gtk::ScrolledWindow::builder()
        .child(&strip)
        .propagate_natural_width(true)
        .hscrollbar_policy(gtk::PolicyType::External)
        .vscrollbar_policy(gtk::PolicyType::Never)
        .build();
    let wheel = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
    let adj = scroll.hadjustment();
    wheel.connect_scroll(move |_, _, dy| {
        adj.set_value(adj.value() + dy * 112.0);
        glib::Propagation::Stop
    });
    scroll.add_controller(wheel);
    let title = gtk::Box::new(Horizontal, 6);
    title.set_valign(gtk::Align::Center);
    title.set_halign(gtk::Align::Center);
    let add = gtk::Button::from_icon_name("list-add-symbolic");
    add.add_css_class("tab-add-btn");
    add.set_tooltip_text(Some("新建标签页 (Ctrl+T)"));
    title.append(&scroll);
    title.append(&add);
    header.set_title_widget(Some(&title));
    let view = gtk::Button::new();
    view.add_css_class("glass-btn");
    view.set_tooltip_text(Some("切换网格 / 列表"));
    let settings = gtk::MenuButton::builder()
        .icon_name("open-menu-symbolic")
        .tooltip_text("显示、主题、预览与排序")
        .build();
    header.pack_end(&settings);
    header.pack_end(&view);
    window.set_titlebar(Some(&header));

    let overlay = gtk::Overlay::new();
    let body = gtk::Box::new(Vertical, 0);
    let stack = gtk::Stack::new();
    stack.set_hhomogeneous(false);
    stack.set_vhomogeneous(false);
    stack.set_vexpand(true);
    body.append(&stack);
    let status = gtk::Label::builder()
        .xalign(0.)
        .hexpand(true)
        .single_line_mode(true)
        .ellipsize(gtk::pango::EllipsizeMode::Middle)
        .build();
    status.add_css_class("status-text");
    let bar = gtk::Box::new(Horizontal, 12);
    bar.add_css_class("glass-statusbar");
    bar.append(&status);
    let hint = gtk::Label::new(Some("Space  预览     Ctrl + 滚轮  缩放"));
    hint.add_css_class("status-text");
    bar.append(&hint);
    let help = help::Help::new();
    bar.append(&help.button);
    body.append(&bar);
    overlay.set_child(Some(&body));
    let toast = gtk::Label::builder()
        .halign(gtk::Align::Center)
        .valign(gtk::Align::End)
        .can_target(false)
        .visible(false)
        .max_width_chars(70)
        .ellipsize(gtk::pango::EllipsizeMode::Middle)
        .build();
    toast.add_css_class("toast-pill");
    overlay.add_overlay(&toast);
    window.set_child(Some(&overlay));

    let browser = Rc::new(Browser {
        window: window.downgrade(),
        state,
        strip,
        grouping: strip::Grouping::new(&overlay),
        pages: RefCell::default(),
        workspace: workspace::Workspace::new(owner),
        active: Cell::new(0),
        serial: Cell::new(0),
        stack,
        overlay,
        preview: OnceCell::new(),
        help,
        status,
        toast,
        toast_timer: RefCell::default(),
    });
    settings.set_create_popup_func(glib::clone!(
        #[weak]
        browser,
        move |button| {
            button.set_popover(Some(&browser.settings()));
        }
    ));
    add.connect_clicked(glib::clone!(
        #[weak]
        browser,
        move |_| browser.duplicate()
    ));
    view.set_icon_name(view_icon(cfg.view_mode));
    view.connect_clicked(glib::clone!(
        #[weak]
        browser,
        move |button| {
            let mode = match browser.state.config.borrow().view_mode {
                ViewMode::Grid => ViewMode::List,
                ViewMode::List => ViewMode::Grid,
            };
            browser.state.config.borrow_mut().view_mode = mode;
            button.set_icon_name(view_icon(mode));
            for tab in browser.pages.borrow().iter().filter_map(Page::tab) {
                tab.apply_view_mode();
            }
            browser.current().focus_content();
            browser.state.save_config();
        }
    ));
    browser.help.button.connect_toggled(glib::clone!(
        #[weak]
        browser,
        move |button| {
            let open = button.is_active();
            if open {
                browser.cancel_drag();
                browser.current().dismiss_peek();
            }
            title.set_sensitive(!open);
            view.set_sensitive(!open);
            settings.set_sensitive(!open);
            browser.help.update(&browser.overlay);
        }
    ));
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    keys.connect_key_pressed(glib::clone!(
        #[weak]
        browser,
        #[upgrade_or]
        glib::Propagation::Proceed,
        move |_, key, _, mods| browser.key(key, mods).into()
    ));
    window.add_controller(keys);

    super::history_buttons::connect(
        &window,
        glib::clone!(
            #[weak]
            browser,
            move |button| {
                if browser.help.is_open() || browser.preview.get().is_some_and(|ql| ql.is_open()) {
                    return;
                }
                let tab = browser.current();
                if button == 8 {
                    tab.go_back();
                } else {
                    tab.go_forward();
                }
            }
        ),
    );
    browser.wire_strip();
    browser.sync_pins();
    browser.start_workspace(dir);
    // Each desktop launch is a new process. Pick up edits from other windows
    // on refocus, without a file monitor or an extra read at startup.
    let first_focus = Cell::new(true);
    window.connect_is_active_notify(glib::clone!(
        #[weak]
        browser,
        move |win| {
            if !win.is_active() {
                browser.cancel_drag();
                return;
            }
            if first_focus.replace(false) {
                return;
            }
            let latest = Config::load();
            {
                let mut cfg = browser.state.config.borrow_mut();
                cfg.folder_preview_percent = latest.folder_preview_percent;
                cfg.folder_preview_delay_ms = latest.folder_preview_delay_ms;
                if cfg.restore_session != latest.restore_session {
                    cfg.restore_session = latest.restore_session;
                    drop(cfg);
                    browser.schedule_save();
                }
            }
            browser.refresh_pins(latest);
        }
    ));
    // The window owns the controller. All callbacks back into it are weak.
    window.connect_close_request(move |win| {
        if let Some(ql) = browser.preview.get() {
            ql.close();
        }
        if !win.is_maximized() && !win.is_fullscreen() {
            let mut cfg = browser.state.config.borrow_mut();
            (cfg.window_width, cfg.window_height) = win.default_size();
        }
        browser.save_workspace();
        browser.state.save_config();
        glib::Propagation::Proceed
    });
    window.present();
}

fn view_icon(mode: ViewMode) -> &'static str {
    match mode {
        ViewMode::Grid => "view-list-symbolic",
        ViewMode::List => "view-grid-symbolic",
    }
}

impl Browser {
    fn current(&self) -> Rc<TabView> {
        self.pages
            .borrow()
            .iter()
            .find(|p| p.id == self.active.get())
            .and_then(Page::tab)
            .cloned()
            .expect("the active page is loaded")
    }

    fn duplicate(self: &Rc<Self>) {
        self.open(self.current().current_dir());
    }

    fn pin_id(&self, path: &std::path::Path) -> Option<u64> {
        self.pages
            .borrow()
            .iter()
            .find(|p| p.pin.as_deref() == Some(path))
            .map(|p| p.id)
    }

    fn pin_path(&self, id: u64) -> Option<PathBuf> {
        self.pages
            .borrow()
            .iter()
            .find(|p| p.id == id)
            .and_then(|p| p.pin.clone())
    }

    fn set_pin(self: &Rc<Self>, path: PathBuf, pinned: bool) {
        let result = self.state.config.borrow_mut().set_pinned(&path, pinned);
        if let Err(err) = result {
            self.notify(&format!("无法保存收藏：{err}"));
            return;
        }
        self.sync_pins();
        self.notify(if pinned {
            "已收藏到标签栏"
        } else {
            "已取消收藏"
        });
    }

    fn refresh_pins(self: &Rc<Self>, latest: Config) {
        let mut cfg = self.state.config.borrow_mut();
        if cfg.pinned_paths != latest.pinned_paths || cfg.pinned_groups != latest.pinned_groups {
            cfg.pinned_paths = latest.pinned_paths;
            cfg.pinned_groups = latest.pinned_groups;
            drop(cfg);
            self.sync_pins();
        }
    }

    fn sync_pins(self: &Rc<Self>) {
        let cfg = self.state.config.borrow();
        let pins = &cfg.pinned_paths;
        let mut pages = self.pages.borrow_mut();
        pages.retain_mut(|page| {
            if page.pin.as_ref().is_some_and(|path| !pins.contains(path)) {
                if !page.is_open() {
                    return false;
                }
                page.pin = None;
                page.group = None;
            }
            true
        });
        for path in pins {
            if pages.iter().any(|p| p.pin.as_ref() == Some(path)) {
                continue;
            }
            // Promote the current tab in place, preserving its history and selection.
            if let Some(page) = pages.iter_mut().find(|p| {
                p.id == self.active.get()
                    && p.pin.is_none()
                    && p.tab().is_some_and(|t| t.current_dir() == *path)
            }) {
                page.pin = Some(path.clone());
            } else {
                pages.push(self.new_page(Some(path.clone())));
            }
        }
        pages.sort_by_key(|p| {
            p.pin
                .as_ref()
                .and_then(|path| pins.iter().position(|v| v == path))
                .unwrap_or(usize::MAX)
        });
        let mut slots: Vec<_> = pages
            .iter()
            .filter(|p| p.pin.is_some())
            .map(|p| Slot {
                id: p.id,
                group: None,
            })
            .collect();
        tab_groups::restore(&mut slots, &cfg.pinned_groups);
        slots.extend(pages.iter().filter(|p| p.pin.is_none()).map(Page::slot));
        tab_groups::dissolve_singles(&mut slots);
        for (page, slot) in pages.iter_mut().zip(slots) {
            page.group = slot.group;
        }
        for page in pages.iter() {
            page.update();
            if let Some(tab) = page.tab() {
                tab.update_star();
            }
        }
        drop(pages);
        drop(cfg);
        if self.active.get() != 0 {
            self.render_strip();
            self.schedule_save();
        }
    }

    fn open(self: &Rc<Self>, dir: PathBuf) {
        let id = self.insert_tab(TabSnapshot::new(dir, &[], &[]), None);
        self.activate(id);
    }

    fn new_page(self: &Rc<Self>, pin: Option<PathBuf>) -> Page {
        let id = self.serial.get() + 1;
        self.serial.set(id);
        let label = gtk::Label::builder()
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .width_chars(5)
            .max_width_chars(14)
            .xalign(0.5)
            .build();
        label.add_css_class("tab-label");
        let pill = gtk::Box::new(Horizontal, 2);
        pill.add_css_class("tab-pill");
        let action = gtk::Button::new();
        action.add_css_class("tab-close-btn");
        pill.append(&label);
        pill.append(&action);
        let browser = self;
        pill.set_cursor_from_name(Some("pointer"));
        let middle = gtk::GestureClick::new();
        middle.set_button(2);
        middle.connect_pressed(glib::clone!(
            #[weak]
            browser,
            move |gesture, _, _, _| {
                gesture.set_state(gtk::EventSequenceState::Claimed);
                browser.close(id);
            }
        ));
        pill.add_controller(middle);
        action.connect_clicked(glib::clone!(
            #[weak]
            browser,
            move |_| {
                if let Some(path) = browser.pin_path(id) {
                    browser.set_pin(path, false);
                } else {
                    browser.close(id);
                }
            }
        ));
        Page {
            id,
            state: PageState::Bookmark,
            pin,
            group: None,
            last_active: Cell::new(0),
            pill,
            label,
            action,
        }
    }

    fn create_tab(self: &Rc<Self>, id: u64, initial: TabSnapshot) -> Rc<TabView> {
        let browser = self;
        let callbacks = TabCallbacks {
            on_title_changed: Box::new(glib::clone!(
                #[weak]
                browser,
                move |id, name| {
                    if browser.active.get() == id {
                        browser.title(&name);
                        browser.schedule_save();
                    }
                    let pages = browser.pages.borrow();
                    if let Some(page) = pages.iter().find(|p| p.id == id && p.pin.is_none()) {
                        page.update();
                        if page.group.is_some() && browser.active.get() == id {
                            browser.render_strip();
                        }
                    }
                }
            )),
            on_status_changed: Box::new(glib::clone!(
                #[weak]
                browser,
                move || {
                    if browser.active.get() == id {
                        browser.update_status();
                    }
                }
            )),
            on_toast: Box::new(glib::clone!(
                #[weak]
                browser,
                move |text| browser.notify(&text)
            )),
            on_open_new_tab: Box::new(glib::clone!(
                #[weak]
                browser,
                move |dir| browser.open(dir)
            )),
            on_pin: Box::new(glib::clone!(
                #[weak]
                browser,
                move |dir, pinned| browser.set_pin(dir, pinned)
            )),
            on_quicklook: Box::new(glib::clone!(
                #[weak]
                browser,
                move |items, index| {
                    let preview = browser.preview.get_or_init(|| {
                        let ql = QuickLook::new(browser.state.clone());
                        browser.overlay.add_overlay(&ql.root);
                        ql.set_on_close_focus(glib::clone!(
                            #[weak]
                            browser,
                            move || browser.current().focus_content()
                        ));
                        ql
                    });
                    preview.open(items, index);
                }
            )),
            on_thumb_size_changed: Box::new(glib::clone!(
                #[weak]
                browser,
                move || {
                    for tab in browser.pages.borrow().iter().filter_map(Page::tab) {
                        tab.apply_grid_zoom();
                    }
                }
            )),
        };
        let tab = TabView::new(
            id,
            initial,
            self.state.clone(),
            Rc::new(callbacks),
            &self.overlay,
        );
        self.stack.add_child(&tab.root);
        tab
    }

    fn title(&self, name: &str) {
        if let Some(win) = self.window.upgrade() {
            win.set_title(Some(&format!("{name} — hfile")));
        }
    }

    fn activate(self: &Rc<Self>, id: u64) {
        let pending = self
            .pages
            .borrow()
            .iter()
            .find(|p| p.id == id)
            .and_then(|p| match &p.state {
                PageState::Loaded(_) => None,
                PageState::Pending(saved) => Some(saved.clone()),
                PageState::Bookmark => Some(TabSnapshot::new(p.pin.clone().unwrap(), &[], &[])),
            });
        if let Some(initial) = pending {
            let tab = self.create_tab(id, initial);
            self.pages
                .borrow_mut()
                .iter_mut()
                .find(|p| p.id == id)
                .unwrap()
                .state = PageState::Loaded(tab);
        }
        self.active.set(id);
        self.pages
            .borrow()
            .iter()
            .find(|p| p.id == id)
            .unwrap()
            .last_active
            .set(glib::monotonic_time());
        if let Some(ql) = self.preview.get() {
            ql.close();
        }
        let tab = self.current();
        self.stack.set_visible_child(&tab.root);
        self.title(&tab.title());
        tab.focus_content();
        self.render_strip();
        self.update_status();
        self.schedule_save();
    }

    fn reveal(&self, pill: &gtk::Box) {
        // Tick precedes allocation. Measure on the next frame so newly added
        // and reordered tabs have their final bounds, not a zero-width box.
        let pill = pill.clone();
        let allocated = Cell::new(false);
        self.strip.add_tick_callback(move |strip, _| {
            if !allocated.replace(true) {
                return glib::ControlFlow::Continue;
            }
            if let Some(scroll) = strip
                .ancestor(gtk::ScrolledWindow::static_type())
                .and_downcast::<gtk::ScrolledWindow>()
            {
                if let Some(bounds) = pill.compute_bounds(strip) {
                    let x = bounds.x() as f64;
                    scroll
                        .hadjustment()
                        .clamp_page(x, x + bounds.width() as f64);
                }
            }
            glib::ControlFlow::Break
        });
    }

    fn close_window(&self) {
        if let Some(ql) = self.preview.get() {
            ql.close();
        }
        if let Some(win) = self.window.upgrade() {
            win.close();
        }
    }

    fn close(self: &Rc<Self>, id: u64) {
        let mut pages = self.pages.borrow_mut();
        let snapshot: Vec<(u64, bool, bool)> = pages
            .iter()
            .map(|p| (p.id, p.is_open(), p.pin.is_some()))
            .collect();
        match plan_close(&snapshot, id) {
            CloseAction::Ignore => return,
            CloseAction::CloseWindow => {
                drop(pages);
                self.close_window();
                return;
            }
            CloseAction::CloseTab {
                next_live,
                remove_pill,
            } => {
                let index = pages.iter().position(|p| p.id == id).unwrap();
                self.workspace.remember_closed(&pages, index);
                let old = std::mem::replace(&mut pages[index].state, PageState::Bookmark);
                if remove_pill {
                    pages.remove(index);
                    let mut slots: Vec<_> = pages.iter().map(Page::slot).collect();
                    tab_groups::dissolve_singles(&mut slots);
                    for (page, slot) in pages.iter_mut().zip(slots) {
                        page.group = slot.group;
                    }
                }
                drop(pages);
                if self.active.get() == id {
                    self.activate(next_live);
                } else {
                    self.render_strip();
                    self.schedule_save();
                }
                if let PageState::Loaded(tab) = old {
                    self.stack.remove(&tab.root);
                }
            }
        }
    }

    fn cycle(self: &Rc<Self>, reverse: bool) {
        let pages = self.pages.borrow();
        let pos = pages
            .iter()
            .position(|p| p.id == self.active.get())
            .unwrap();
        let delta = if reverse { pages.len() - 1 } else { 1 };
        let next = pages[(pos + delta) % pages.len()].id;
        drop(pages);
        self.activate(next);
    }

    fn update_status(&self) {
        self.status.set_label(&self.current().status_summary());
    }

    fn notify(self: &Rc<Self>, text: &str) {
        if let Some(old) = self.toast_timer.take() {
            old.remove();
        }
        self.toast.set_label(text);
        self.toast.set_visible(true);
        let browser = self;
        self.toast_timer.replace(Some(glib::timeout_add_local_once(
            Duration::from_millis(2200),
            glib::clone!(
                #[weak]
                browser,
                move || {
                    browser.toast_timer.take();
                    browser.toast.set_visible(false);
                }
            ),
        )));
    }

    fn refresh(&self) {
        self.state.save_config();
        for tab in self.pages.borrow().iter().filter_map(Page::tab) {
            tab.rebuild_list_model();
        }
    }

    fn set_show_hidden(&self, show: bool) {
        self.state.config.borrow_mut().show_hidden = show;
        self.refresh();
        let tab = self.current();
        if tab.jump_open() {
            tab.scan_jump();
        }
    }

    fn settings(self: &Rc<Self>) -> gtk::Popover {
        let browser = self;
        let cfg = self.state.config.borrow();
        let pop = gtk::Popover::new();
        pop.add_css_class("glass-popover");
        let panel = gtk::Box::new(Vertical, 8);
        panel.set_width_request(232);
        let sort = gtk::DropDown::from_strings(&["按名称", "按修改时间", "按大小", "按类型"]);
        let keys = [SortBy::Name, SortBy::Modified, SortBy::Size, SortBy::Kind];
        sort.set_selected(keys.iter().position(|key| *key == cfg.sort_by).unwrap() as u32);
        sort.connect_selected_notify(glib::clone!(
            #[weak]
            browser,
            move |d| {
                browser.state.config.borrow_mut().sort_by = keys[d.selected() as usize];
                browser.refresh();
            }
        ));
        panel.append(&sort);
        let reverse = gtk::CheckButton::with_label("降序");
        reverse.set_active(!cfg.sort_asc);
        reverse.connect_toggled(glib::clone!(
            #[weak]
            browser,
            move |b| {
                browser.state.config.borrow_mut().sort_asc = !b.is_active();
                browser.refresh();
            }
        ));
        panel.append(&reverse);
        let hidden = gtk::CheckButton::with_label("显示隐藏文件   Ctrl+H");
        hidden.set_active(cfg.show_hidden);
        hidden.connect_toggled(glib::clone!(
            #[weak]
            browser,
            move |b| browser.set_show_hidden(b.is_active())
        ));
        panel.append(&hidden);
        let restore = gtk::CheckButton::with_label("启动时恢复上次会话");
        restore.set_tooltip_text(Some("关闭后清除上次会话，不影响收藏和最近访问"));
        restore.set_active(cfg.restore_session);
        restore.connect_toggled(glib::clone!(
            #[weak]
            browser,
            move |b| browser.toggle_restore(b)
        ));
        panel.append(&restore);
        panel.append(&gtk::Separator::new(Horizontal));
        let dark = gtk::CheckButton::with_label("深色主题");
        dark.set_active(cfg.theme == Theme::Dark);
        dark.connect_toggled(glib::clone!(
            #[weak]
            browser,
            move |b| {
                browser.state.config.borrow_mut().theme = if b.is_active() {
                    Theme::Dark
                } else {
                    Theme::Light
                };
                browser.state.apply_theme();
                browser.state.save_config();
            }
        ));
        panel.append(&dark);
        let glass = gtk::CheckButton::with_label("透明玻璃");
        glass.set_active(cfg.glass_enabled);
        let opacity = gtk::Scale::with_range(Horizontal, 55., 100., 1.);
        opacity.add_css_class("glass-scale");
        opacity.set_draw_value(true);
        opacity.set_value_pos(gtk::PositionType::Right);
        opacity.set_format_value_func(|_, v| format!("{v:.0}%"));
        opacity.set_value(cfg.opacity * 100.);
        glass
            .bind_property("active", &opacity, "sensitive")
            .sync_create()
            .build();
        glass.connect_toggled(glib::clone!(
            #[weak]
            browser,
            move |b| {
                browser.state.config.borrow_mut().glass_enabled = b.is_active();
                browser.state.apply_theme_css();
                browser.state.save_config();
            }
        ));
        opacity.connect_value_changed(glib::clone!(
            #[weak]
            browser,
            move |s| {
                browser.state.config.borrow_mut().opacity = s.value() / 100.;
                browser.state.apply_theme_css();
            }
        ));
        pop.connect_closed(glib::clone!(
            #[weak]
            browser,
            move |_| browser.state.save_config()
        ));
        panel.append(&glass);
        panel.append(&opacity);
        panel.append(&gtk::Separator::new(Horizontal));
        let label = gtk::Label::new(Some("文件夹悬停预览"));
        label.set_xalign(0.0);
        label.add_css_class("list-name");
        panel.append(&label);
        let size = gtk::Scale::with_range(Horizontal, Config::MIN_PREVIEW_PERCENT as f64, 100., 1.);
        size.add_css_class("glass-scale");
        size.set_draw_value(true);
        size.set_value_pos(gtk::PositionType::Right);
        size.set_format_value_func(|_, v| format!("{v:.0}%"));
        size.set_value(cfg.folder_preview_percent as f64);
        size.set_tooltip_text(Some("按窗口宽高缩放，100% 铺满窗口内容区"));
        size.connect_value_changed(glib::clone!(
            #[weak]
            browser,
            move |s| {
                browser.state.config.borrow_mut().folder_preview_percent = s.value().round() as u32;
            }
        ));
        let size_row = gtk::Box::new(Horizontal, 6);
        size_row.append(&gtk::Label::new(Some("大小")));
        size.set_hexpand(true);
        size_row.append(&size);
        panel.append(&size_row);
        let delay_row = gtk::Box::new(Horizontal, 6);
        delay_row.append(&gtk::Label::new(Some("延迟")));
        let delay =
            gtk::Scale::with_range(Horizontal, 0., Config::MAX_PREVIEW_DELAY_MS as f64, 10.);
        delay.add_css_class("glass-scale");
        delay.set_hexpand(true);
        delay.set_draw_value(true);
        delay.set_value_pos(gtk::PositionType::Right);
        delay.set_format_value_func(|_, v| {
            if v < 0.5 {
                "立即".into()
            } else {
                format!("{v:.0} ms")
            }
        });
        delay.set_value(cfg.folder_preview_delay_ms as f64);
        delay.set_tooltip_text(Some("移到最左端立即预览，无需等待"));
        delay.connect_value_changed(glib::clone!(
            #[weak]
            browser,
            move |s| {
                browser.state.config.borrow_mut().folder_preview_delay_ms =
                    s.value().round() as u32;
            }
        ));
        delay_row.append(&delay);
        panel.append(&delay_row);
        let clear = gtk::Button::with_label("清理预览缓存");
        clear.add_css_class("glass-btn");
        clear.connect_clicked(glib::clone!(
            #[weak]
            browser,
            #[weak]
            pop,
            move |_| {
                pop.popdown();
                browser.state.mem_cache.borrow_mut().clear();
                glib::spawn_future_local(async move {
                    if let Ok(n) = gtk::gio::spawn_blocking(thumb::clear_cache).await {
                        browser.notify(&format!("已清理 {}", format_size(n)));
                    }
                });
            }
        ));
        panel.append(&clear);
        pop.set_child(Some(&panel));
        pop
    }

    fn key(self: &Rc<Self>, key: gdk::Key, mods: gdk::ModifierType) -> bool {
        use gdk::{Key as K, ModifierType as M};
        let key = key.to_lower();
        let ctrl = mods.contains(M::CONTROL_MASK);
        let shift = mods.contains(M::SHIFT_MASK);
        let alt = mods.contains(M::ALT_MASK);
        let Some(win) = self.window.upgrade() else {
            return false;
        };
        let focus = gtk::prelude::GtkWindowExt::focus(&win);
        if focus
            .as_ref()
            .is_some_and(|w| w.ancestor(gtk::Popover::static_type()).is_some())
        {
            return false;
        }
        let editing = focus.is_some_and(|w| w.is::<gtk::Editable>());
        if self.help.key(key, editing, !ctrl && !alt) {
            return true;
        }
        if key == K::Escape && self.cancel_drag() {
            return true;
        }
        if self.menu_key(key, ctrl || alt) {
            return true;
        }
        if ctrl && shift && !alt && key == K::t {
            self.reopen_closed();
            return true;
        }
        if let Some(ql) = self.preview.get().filter(|q| q.is_open()) {
            match key {
                K::Escape | K::space => ql.close(),
                K::w if ctrl && shift => self.close_window(),
                K::w if ctrl => self.close(self.active.get()),
                K::q if ctrl => self.close_window(),
                K::t if ctrl => self.duplicate(),
                K::Tab | K::ISO_Left_Tab if ctrl => self.cycle(shift),
                K::Page_Up if ctrl => self.cycle(true),
                K::Page_Down if ctrl => self.cycle(false),
                K::Left => ql.step(-1),
                K::Right => ql.step(1),
                K::plus | K::equal => ql.zoom_in(),
                K::minus => ql.zoom_out(),
                K::_0 => ql.zoom_reset(),
                K::m => ql.toggle_video_mute(),
                K::p => ql.toggle_video_play(),
                _ => return false,
            }
            return true;
        }
        let tab = self.current();
        match (ctrl, alt, key) {
            (false, false, K::Escape) if tab.dismiss_peek() => (),
            (true, false, K::t) => self.duplicate(),
            (true, false, K::w) if shift => self.close_window(),
            (true, false, K::w) => self.close(tab.id),
            (true, false, K::q) => self.close_window(),
            (true, false, K::Tab | K::ISO_Left_Tab) => self.cycle(shift),
            (true, false, K::Page_Up) => self.cycle(true),
            (true, false, K::Page_Down) => self.cycle(false),
            (true, false, K::l) => tab.focus_path_entry(),
            (true, false, K::f) => tab.focus_search(),
            (true, false, K::h) => {
                let show = !self.state.config.borrow().show_hidden;
                self.set_show_hidden(show);
            }
            _ if editing => return false,
            (false, true, K::Left) | (false, false, K::Back) => tab.go_back(),
            (false, true, K::Right) | (false, false, K::Forward) => tab.go_forward(),
            (false, true, K::Up) | (false, false, K::BackSpace) => tab.go_up(),
            (false, true, K::Home) => tab.go_home(),
            (false, true, K::Return | K::KP_Enter) => tab.show_properties(Some(win.upcast_ref())),
            (true, false, K::d) => tab.toggle_pin(),
            (true, false, K::a) => tab.select_all(),
            (true, false, K::c) if shift => tab.copy_paths_as_text(),
            (true, false, K::c) => tab.copy_or_cut(false),
            (true, false, K::x) => tab.copy_or_cut(true),
            (true, false, K::v) => tab.paste(),
            (true, false, K::n) if shift => tab.prompt_new_folder(Some(win.upcast_ref())),
            (true, false, K::n) => {
                if let Err(e) = crate::fs_ops::open_new_window(&tab.current_dir()) {
                    self.notify(&e);
                }
            }
            (false, false, K::F2) => tab.prompt_rename(Some(win.upcast_ref())),
            (false, false, K::F4) => tab.open_terminal_here(),
            (false, false, K::F5) | (true, false, K::r) => tab.reload(),
            (false, false, K::Delete | K::KP_Delete) if shift => {
                tab.prompt_delete_permanently(Some(win.upcast_ref()));
            }
            (false, false, K::Delete | K::KP_Delete) => tab.trash_selected(),
            (false, false, K::space) => tab.trigger_quicklook(),
            _ => return false,
        }
        true
    }
}

#[derive(Debug, PartialEq, Eq)]
enum CloseAction {
    Ignore,
    CloseWindow,
    CloseTab { next_live: u64, remove_pill: bool },
}

/// `is_live` counts both pending and loaded work tabs. Idle bookmarks never
/// keep the window open or get activated by closing a tab.
fn plan_close(pages: &[(u64, bool, bool)], id: u64) -> CloseAction {
    let Some(index) = pages.iter().position(|(pid, _, _)| *pid == id) else {
        return CloseAction::Ignore;
    };
    let (_, is_live, is_pinned) = pages[index];
    if !is_live {
        return CloseAction::Ignore;
    }
    let live_count = pages.iter().filter(|(_, live, _)| *live).count();
    if live_count <= 1 {
        return CloseAction::CloseWindow;
    }
    let next_live = pages[index + 1..]
        .iter()
        .find(|(_, live, _)| *live)
        .or_else(|| pages[..index].iter().rev().find(|(_, live, _)| *live))
        .map(|(pid, _, _)| *pid)
        .expect("at least one other live tab exists");
    CloseAction::CloseTab {
        next_live,
        remove_pill: !is_pinned,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_last_live_tab_closes_window_even_with_pinned_bookmarks() {
        // 4 unloaded bookmarks + 1 active normal tab
        let pages = [
            (1, false, true),
            (2, false, true),
            (3, false, true),
            (4, false, true),
            (5, true, false),
        ];
        assert_eq!(plan_close(&pages, 5), CloseAction::CloseWindow);

        // 1 active pinned tab + 3 unloaded bookmarks
        let pages = [
            (1, true, true),
            (2, false, true),
            (3, false, true),
            (4, false, true),
        ];
        assert_eq!(plan_close(&pages, 1), CloseAction::CloseWindow);
    }

    #[test]
    fn closing_unloaded_bookmark_is_ignored() {
        let pages = [(1, false, true), (2, true, false)];
        assert_eq!(plan_close(&pages, 1), CloseAction::Ignore);
    }

    #[test]
    fn closing_tab_switches_only_to_another_live_tab() {
        // Pin 1 is live, Pin 2 & 3 are unloaded, normal tab 4 is live
        let pages = [
            (1, true, true),
            (2, false, true),
            (3, false, true),
            (4, true, false),
        ];
        assert_eq!(
            plan_close(&pages, 4),
            CloseAction::CloseTab {
                next_live: 1,
                remove_pill: true,
            }
        );
        assert_eq!(
            plan_close(&pages, 1),
            CloseAction::CloseTab {
                next_live: 4,
                remove_pill: false,
            }
        );
    }
}
