use super::*;

pub(super) struct Help {
    pub button: gtk::ToggleButton,
    sheet: OnceCell<Sheet>,
}

impl Help {
    pub fn new() -> Self {
        let button = gtk::ToggleButton::with_label("F1  快捷键");
        button.add_css_class("help-button");
        button.set_focus_on_click(false);
        button.set_tooltip_text(Some("快捷键与鼠标操作 (F1 / ?)"));
        Self {
            button,
            sheet: OnceCell::new(),
        }
    }

    pub fn is_open(&self) -> bool {
        self.button.is_active()
    }

    fn sheet(&self) -> &Sheet {
        self.sheet.get_or_init(|| Sheet::new(&self.button))
    }

    pub fn update(&self, overlay: &gtk::Overlay) {
        let sheet = self.sheet();
        if self.is_open() {
            // Quick Look is also created lazily. Always stack above it.
            overlay.add_overlay(&sheet.layer);
            sheet.scroll.vadjustment().set_value(0.);
        } else {
            overlay.remove_overlay(&sheet.layer);
        }
    }

    // Keep focus in the underlying widget: leaving the path entry cancels a jump.
    pub fn key(&self, key: gdk::Key, editing: bool, allow_toggle: bool) -> bool {
        use gdk::Key as K;
        use gtk::ScrollType as S;
        let open = self.is_open();
        if allow_toggle && (key == K::F1 || (key == K::question && (open || !editing))) {
            self.button.set_active(!open);
            return true;
        }
        if !open {
            return false;
        }
        let action = match key {
            K::Escape => {
                self.button.set_active(false);
                return true;
            }
            K::Up => S::StepUp,
            K::Down => S::StepDown,
            K::Page_Up => S::PageUp,
            K::Page_Down => S::PageDown,
            K::Home => S::Start,
            K::End => S::End,
            _ => return true,
        };
        self.sheet().scroll.emit_scroll_child(action, false);
        true
    }
}

struct Sheet {
    layer: gtk::Overlay,
    scroll: gtk::ScrolledWindow,
}

impl Sheet {
    fn new(button: &gtk::ToggleButton) -> Self {
        let layer = gtk::Overlay::new();
        layer.set_can_focus(false);
        let shade = gtk::DrawingArea::new();
        shade.add_css_class("help-shade");
        layer.set_child(Some(&shade));
        let panel = gtk::Box::new(Vertical, 0);
        panel.set_halign(gtk::Align::Center);
        panel.set_valign(gtk::Align::Center);
        panel.add_css_class("help-sheet");
        layer.add_overlay(&panel);

        let title = gtk::Box::new(Horizontal, 10);
        title.add_css_class("help-heading");
        title.append(&gtk::Image::from_icon_name("input-keyboard-symbolic"));
        let heading = gtk::Label::new(Some("快捷键与鼠标操作"));
        heading.set_xalign(0.);
        heading.set_hexpand(true);
        title.append(&heading);
        let hint = gtk::Label::new(Some("Esc 关闭"));
        hint.add_css_class("status-text");
        title.append(&hint);
        let close = gtk::Button::from_icon_name("window-close-symbolic");
        close.add_css_class("flat");
        close.set_tooltip_text(Some("关闭帮助"));
        title.append(&close);
        panel.append(&title);

        let columns = gtk::Box::new(Horizontal, 36);
        columns.add_css_class("help-columns");
        let left = gtk::Box::new(Vertical, 16);
        let right = gtk::Box::new(Vertical, 16);
        for column in [&left, &right] {
            column.set_width_request(316);
            columns.append(column);
        }
        group(
            &left,
            "目录导航",
            &[
                ("后退 / 前进", "Alt + ← / →|鼠标侧键"),
                ("上级目录", "Alt + ↑|Backspace"),
                ("主目录", "Alt + Home"),
                ("编辑路径与快跳", "Ctrl + L"),
                ("过滤当前目录", "Ctrl + F"),
                ("刷新目录", "F5|Ctrl + R"),
                ("切换隐藏文件可见性", "Ctrl + H"),
                ("缩放网格", "Ctrl + 滚轮"),
                ("收藏 / 取消收藏", "Ctrl + D"),
            ],
        );
        group(
            &left,
            "标签页与窗口",
            &[
                ("新建标签页", "Ctrl + T"),
                ("在新标签页打开", "中键点击文件夹"),
                ("关闭标签页", "Ctrl + W|中键点击标签"),
                ("恢复关闭的标签页", "Ctrl + Shift + T"),
                ("下一标签页", "Ctrl + Tab|Ctrl + PgDn"),
                ("上一标签页", "Ctrl + Shift + Tab|Ctrl + PgUp"),
                ("标签分组", "拖到另一标签中央停留后松开"),
                ("新建窗口", "Ctrl + N"),
                ("关闭窗口", "Ctrl + Q|Ctrl + Shift + W"),
            ],
        );
        group(
            &right,
            "文件操作",
            &[
                ("全选", "Ctrl + A"),
                ("复制 / 剪切 / 粘贴", "Ctrl + C|Ctrl + X|Ctrl + V"),
                ("复制路径", "Ctrl + Shift + C"),
                ("新建文件夹", "Ctrl + Shift + N"),
                ("重命名", "F2"),
                ("在此处打开终端", "F4"),
                ("移入回收站", "Delete"),
                ("永久删除", "Shift + Delete"),
                ("文件或目录属性", "Alt + Enter"),
            ],
        );
        group(
            &right,
            "预览与帮助",
            &[
                ("预览文件夹内容", "悬停文件夹"),
                ("打开 / 关闭文件预览", "Space"),
                ("上一个 / 下一个文件", "←|→"),
                ("缩放图片", "滚轮|+|−"),
                ("图片适应窗口", "0"),
                ("视频播放 / 暂停", "P"),
                ("视频静音 / 取消静音", "M"),
                ("退出预览 / 收起文件夹浮层", "Esc"),
                ("快捷键帮助", "F1|?"),
            ],
        );
        let scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_width(true)
            .propagate_natural_height(true)
            .child(&columns)
            .build();
        panel.append(&scroll);
        shade.connect_resize(move |_, width, _| {
            let wide = width >= 780;
            columns.set_orientation(if wide { Horizontal } else { Vertical });
            columns.set_homogeneous(wide);
            columns.set_spacing(if wide { 36 } else { 16 });
        });
        close.connect_clicked(glib::clone!(
            #[weak]
            button,
            move |_| button.set_active(false)
        ));
        let outside = gtk::GestureClick::new();
        outside.connect_released(glib::clone!(
            #[weak]
            button,
            move |_, _, _, _| button.set_active(false)
        ));
        shade.add_controller(outside);
        Self { layer, scroll }
    }
}

fn group(column: &gtk::Box, title: &str, rows: &[(&str, &str)]) {
    let section = gtk::Box::new(Vertical, 3);
    let heading = gtk::Label::new(Some(title));
    heading.set_xalign(0.);
    heading.add_css_class("help-section");
    section.append(&heading);
    for &(description, keys) in rows {
        let row = gtk::Box::new(Horizontal, 5);
        let label = gtk::Label::new(Some(description));
        label.set_xalign(0.);
        label.set_hexpand(true);
        label.set_margin_end(10);
        row.append(&label);
        for text in keys.split('|') {
            let key = gtk::Label::new(Some(text));
            key.add_css_class("keycap");
            row.append(&key);
        }
        section.append(&row);
    }
    column.append(&section);
}
