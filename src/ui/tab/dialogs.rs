use super::{background, TabView};
use crate::archive::{
    compress_paths, default_archive_name, extract_archive, is_extractable, ArchiveError,
    CompressFormat,
};
use crate::config::shorten_home;
use crate::fs_ops::{
    apps_for_file, compute_paths_stats, content_type_description, create_file, delete_permanently,
    format_mtime, format_size, open_with_app, MediaKind,
};
use gtk4::{gdk, gio, glib, prelude::*};
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

pub(super) fn attach_dialog_close_keys(dialog: &gtk4::Window) {
    let key = gtk4::EventControllerKey::new();
    let d_weak = dialog.downgrade();
    key.connect_key_pressed(move |_, keyval, _, mods| {
        let lower = keyval.to_lower();
        let ctrl = mods.contains(gdk::ModifierType::CONTROL_MASK);
        if lower == gdk::Key::Escape || (ctrl && lower == gdk::Key::w) {
            if let Some(d) = d_weak.upgrade() {
                d.close();
            }
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    dialog.add_controller(key);
}

fn new_modal_dialog(title: &str, width: i32, parent_win: Option<&gtk4::Window>) -> gtk4::Window {
    let dialog = gtk4::Window::builder()
        .title(title)
        .modal(true)
        .resizable(false)
        .default_width(width)
        .build();
    dialog.add_css_class("hfile-window");
    if let Some(w) = parent_win {
        dialog.set_transient_for(Some(w));
    }
    attach_dialog_close_keys(&dialog);
    dialog
}

fn dialog_vbox() -> gtk4::Box {
    let vbox = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
    vbox.set_margin_top(16);
    vbox.set_margin_bottom(16);
    vbox.set_margin_start(16);
    vbox.set_margin_end(16);
    vbox
}

fn select_file_stem(entry: &gtk4::Entry, name: &str) {
    if let Some(dot) = name.rfind('.') {
        if dot > 0 {
            let end = name[..dot].chars().count() as i32;
            entry.select_region(0, end);
            return;
        }
    }
    entry.select_region(0, -1);
}

impl TabView {
    pub fn window(&self) -> Option<gtk4::Window> {
        self.root
            .root()
            .and_then(|r| r.downcast::<gtk4::Window>().ok())
    }

    pub fn prompt_new_file(self: &Rc<Self>, parent_win: Option<&gtk4::Window>) {
        let dir = self.current_dir();
        let default_name = "新建文档.txt";
        let dialog = new_modal_dialog("新建文档", 360, parent_win);
        let vbox = dialog_vbox();

        let label = gtk4::Label::new(Some("文件名称："));
        label.set_xalign(0.0);
        label.add_css_class("list-name");

        let entry = gtk4::Entry::new();
        entry.add_css_class("glass-entry");
        entry.set_text(default_name);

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
                    match create_file(&dir, &name) {
                        Ok(_) => {
                            (tab.callbacks.on_toast)(format!("已创建文档 {}", name.trim()));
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

        dialog.present();
        entry.grab_focus();
        select_file_stem(&entry, default_name);
    }

    pub fn prompt_delete_permanently(self: &Rc<Self>, parent_win: Option<&gtk4::Window>) {
        let paths = self.selected_paths();
        if paths.is_empty() {
            return;
        }
        let dialog = new_modal_dialog("永久删除", 400, parent_win);
        let vbox = dialog_vbox();

        let title_text = if paths.len() == 1 {
            let name = paths[0]
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("此项目");
            format!("确定永久删除 “{name}” 吗？")
        } else {
            format!("确定永久删除所选的 {} 个项目吗？", paths.len())
        };
        let title = gtk4::Label::new(Some(&title_text));
        title.set_xalign(0.0);
        title.set_wrap(true);
        title.add_css_class("list-name");

        let sub = gtk4::Label::new(Some("永久删除后无法从回收站恢复。"));
        sub.set_xalign(0.0);
        sub.add_css_class("status-text");

        let btn_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        btn_row.set_halign(gtk4::Align::End);
        let cancel_btn = gtk4::Button::with_label("取消");
        cancel_btn.add_css_class("glass-btn");
        let del_btn = gtk4::Button::with_label("永久删除");
        del_btn.add_css_class("glass-btn");
        del_btn.add_css_class("danger-btn");
        btn_row.append(&cancel_btn);
        btn_row.append(&del_btn);

        vbox.append(&title);
        vbox.append(&sub);
        vbox.append(&btn_row);
        dialog.set_child(Some(&vbox));

        let d_cancel = dialog.clone();
        cancel_btn.connect_clicked(move |_| d_cancel.close());

        let tab_weak = Rc::downgrade(self);
        let d_ok = dialog.clone();
        del_btn.connect_clicked(move |_| {
            d_ok.close();
            let Some(tab) = tab_weak.upgrade() else {
                return;
            };
            let target_paths = paths.clone();
            let tab_w = Rc::downgrade(&tab);
            background(
                move || delete_permanently(&target_paths),
                move |res| {
                    let Some(tab) = tab_w.upgrade() else {
                        return;
                    };
                    match res {
                        Ok(n) => {
                            (tab.callbacks.on_toast)(format!("已永久删除 {n} 项"));
                            tab.reload();
                        }
                        Err(e) => {
                            (tab.callbacks.on_toast)(format!("永久删除失败：{e}"));
                            tab.reload();
                        }
                    }
                },
            );
        });

        dialog.present();
        cancel_btn.grab_focus();
    }

    pub fn extract_selected_here(self: &Rc<Self>) {
        let archives: Vec<PathBuf> = self
            .selected_paths()
            .into_iter()
            .filter(|p| p.is_file() && is_extractable(p))
            .collect();
        if archives.is_empty() {
            return;
        }
        self.extract_archives(archives, self.current_dir());
    }

    pub fn prompt_extract_to(self: &Rc<Self>, parent_win: Option<&gtk4::Window>) {
        let archives: Vec<PathBuf> = self
            .selected_paths()
            .into_iter()
            .filter(|p| p.is_file() && is_extractable(p))
            .collect();
        if archives.is_empty() {
            return;
        }
        let dialog = gtk4::FileDialog::builder()
            .title("选择解压目标文件夹")
            .modal(true)
            .initial_folder(&gio::File::for_path(self.current_dir()))
            .build();
        let tab_weak = Rc::downgrade(self);
        dialog.select_folder(parent_win, gio::Cancellable::NONE, move |res| {
            if let Ok(folder) = res {
                if let (Some(tab), Some(dest_dir)) = (tab_weak.upgrade(), folder.path()) {
                    tab.extract_archives(archives, dest_dir);
                }
            }
        });
    }

    fn extract_archives(self: &Rc<Self>, archives: Vec<PathBuf>, dest_dir: PathBuf) {
        if archives.is_empty() {
            return;
        }
        if archives.len() == 1 {
            let name = archives[0]
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("压缩包");
            (self.callbacks.on_toast)(format!("正在解压 {name}…"));
        } else {
            (self.callbacks.on_toast)(format!("正在解压 {} 个压缩包…", archives.len()));
        }
        let queue: VecDeque<PathBuf> = archives.into_iter().collect();
        self.extract_next_archive(queue, dest_dir, None, false, 0, None, Vec::new());
    }

    #[allow(clippy::too_many_arguments)]
    fn extract_next_archive(
        self: &Rc<Self>,
        mut queue: VecDeque<PathBuf>,
        dest_dir: PathBuf,
        password: Option<String>,
        wrong_password: bool,
        done_count: usize,
        last_out: Option<PathBuf>,
        mut errors: Vec<String>,
    ) {
        let Some(archive) = queue.pop_front() else {
            if done_count > 0 && dest_dir == self.current_dir() {
                self.reload();
            }
            if errors.is_empty() {
                if done_count == 1 {
                    let target = last_out
                        .as_deref()
                        .map(|p| {
                            if dest_dir == self.current_dir() {
                                p.file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("目标位置")
                                    .to_string()
                            } else {
                                shorten_home(p)
                            }
                        })
                        .unwrap_or_else(|| "目标位置".to_string());
                    (self.callbacks.on_toast)(format!("已解压到 {target}"));
                } else if done_count > 1 {
                    (self.callbacks.on_toast)(format!("已解压 {done_count} 个压缩包"));
                }
            } else if done_count == 0 {
                (self.callbacks.on_toast)(format!("解压失败：{}", errors[0]));
            } else {
                (self.callbacks.on_toast)(format!(
                    "已解压 {done_count} 个，{} 个失败：{}",
                    errors.len(),
                    errors[0]
                ));
            }
            return;
        };

        let archive_job = archive.clone();
        let dest_job = dest_dir.clone();
        let pwd_job = password.clone();
        let tab_weak = Rc::downgrade(self);
        background(
            move || extract_archive(&archive_job, &dest_job, pwd_job.as_deref()),
            move |res| {
                let Some(tab) = tab_weak.upgrade() else {
                    return;
                };
                match res {
                    Ok(out_path) => {
                        tab.extract_next_archive(
                            queue,
                            dest_dir,
                            None,
                            false,
                            done_count + 1,
                            Some(out_path),
                            errors,
                        );
                    }
                    Err(ArchiveError::PasswordRequired) => {
                        queue.push_front(archive.clone());
                        tab.prompt_archive_password(
                            &archive,
                            password.is_some() || wrong_password,
                            queue,
                            dest_dir,
                            done_count,
                            last_out,
                            errors,
                        );
                    }
                    Err(ArchiveError::Message(err)) => {
                        let name = archive
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("压缩包");
                        errors.push(format!("{name}：{err}"));
                        tab.extract_next_archive(
                            queue, dest_dir, None, false, done_count, last_out, errors,
                        );
                    }
                }
            },
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn prompt_archive_password(
        self: &Rc<Self>,
        archive: &Path,
        retry: bool,
        queue: VecDeque<PathBuf>,
        dest_dir: PathBuf,
        done_count: usize,
        last_out: Option<PathBuf>,
        errors: Vec<String>,
    ) {
        let win = self.window();
        let dialog = new_modal_dialog("输入解压密码", 380, win.as_ref());
        let vbox = dialog_vbox();

        let name = archive
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("压缩包");
        let prompt = if retry {
            format!("“{name}” 密码错误，请重新输入：")
        } else {
            format!("“{name}” 已加密，请输入密码：")
        };
        let label = gtk4::Label::new(Some(&prompt));
        label.set_xalign(0.0);
        label.set_wrap(true);
        label.add_css_class("list-name");

        let entry = gtk4::PasswordEntry::new();
        entry.set_show_peek_icon(true);
        entry.add_css_class("glass-entry");

        let btn_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        btn_row.set_halign(gtk4::Align::End);
        let cancel_btn = gtk4::Button::with_label("取消");
        cancel_btn.add_css_class("glass-btn");
        let ok_btn = gtk4::Button::with_label("解压");
        ok_btn.add_css_class("glass-btn");
        btn_row.append(&cancel_btn);
        btn_row.append(&ok_btn);

        vbox.append(&label);
        vbox.append(&entry);
        vbox.append(&btn_row);
        dialog.set_child(Some(&vbox));

        let submitted = Rc::new(std::cell::Cell::new(false));
        let state = Rc::new(std::cell::RefCell::new(Some((
            queue, dest_dir, done_count, last_out, errors,
        ))));

        let tab_weak = Rc::downgrade(self);
        let do_submit = {
            let dialog = dialog.clone();
            let entry = entry.clone();
            let submitted = submitted.clone();
            let state = state.clone();
            move || {
                if submitted.replace(true) {
                    return;
                }
                let pwd = entry.text().to_string();
                let payload = state.borrow_mut().take();
                dialog.close();
                if let (Some(tab), Some((q, dest, done, last, errs))) =
                    (tab_weak.upgrade(), payload)
                {
                    tab.extract_next_archive(q, dest, Some(pwd), true, done, last, errs);
                }
            }
        };

        let s1 = do_submit.clone();
        ok_btn.connect_clicked(move |_| s1());
        let s2 = do_submit.clone();
        entry.connect_activate(move |_| s2());

        let d_cancel = dialog.clone();
        cancel_btn.connect_clicked(move |_| d_cancel.close());

        let tab_weak_close = Rc::downgrade(self);
        dialog.connect_close_request(move |_| {
            if !submitted.get() {
                if let (Some(tab), Some((mut q, dest, done, last, errs))) =
                    (tab_weak_close.upgrade(), state.borrow_mut().take())
                {
                    // Skip the cancelled archive and finish remaining items (or refresh if any succeeded).
                    let _ = q.pop_front();
                    tab.extract_next_archive(q, dest, None, false, done, last, errs);
                }
            }
            glib::Propagation::Proceed
        });

        dialog.present();
        entry.grab_focus();
    }

    pub fn prompt_compress(self: &Rc<Self>, parent_win: Option<&gtk4::Window>) {
        let sources = self.selected_paths();
        if sources.is_empty() {
            return;
        }
        let dir = self.current_dir();
        let dialog = new_modal_dialog("压缩", 400, parent_win);
        let vbox = dialog_vbox();

        let desc = if sources.len() == 1 {
            let name = sources[0]
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("所选项目");
            format!("压缩 “{name}”：")
        } else {
            format!("压缩所选的 {} 个项目：", sources.len())
        };
        let label = gtk4::Label::new(Some(&desc));
        label.set_xalign(0.0);
        label.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
        label.add_css_class("list-name");

        let default_name = default_archive_name(&sources, &dir, CompressFormat::Zip);
        let entry = gtk4::Entry::new();
        entry.add_css_class("glass-entry");
        entry.set_text(&default_name);

        let fmt_labels: Vec<&str> = CompressFormat::ALL.iter().map(|f| f.label()).collect();
        let fmt_drop = gtk4::DropDown::from_strings(&fmt_labels);
        fmt_drop.set_selected(0);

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
        vbox.append(&fmt_drop);
        vbox.append(&btn_row);
        dialog.set_child(Some(&vbox));

        let tab_weak = Rc::downgrade(self);
        let do_compress = {
            let dialog = dialog.clone();
            let entry = entry.clone();
            let fmt_drop = fmt_drop.clone();
            move || {
                let raw_name = entry.text().to_string();
                let format = CompressFormat::ALL
                    .get(fmt_drop.selected() as usize)
                    .copied()
                    .unwrap_or(CompressFormat::Zip);
                dialog.close();
                let Some(tab) = tab_weak.upgrade() else {
                    return;
                };
                (tab.callbacks.on_toast)("正在压缩…".to_string());
                let sources_job = sources.clone();
                let dir_job = dir.clone();
                let tab_w = Rc::downgrade(&tab);
                background(
                    move || compress_paths(&sources_job, &dir_job, &raw_name, format),
                    move |res| {
                        let Some(tab) = tab_w.upgrade() else {
                            return;
                        };
                        match res {
                            Ok(path) => {
                                let name = path
                                    .file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("压缩包");
                                (tab.callbacks.on_toast)(format!("已创建 {name}"));
                                tab.reload();
                            }
                            Err(e) => {
                                (tab.callbacks.on_toast)(format!("压缩失败：{e}"));
                            }
                        }
                    },
                );
            }
        };

        let c1 = do_compress.clone();
        ok_btn.connect_clicked(move |_| c1());
        let c2 = do_compress.clone();
        entry.connect_activate(move |_| c2());

        let d_cancel = dialog.clone();
        cancel_btn.connect_clicked(move |_| d_cancel.close());

        dialog.present();
        entry.grab_focus();
        entry.select_region(0, -1);
    }

    pub fn prompt_copy_or_move_to(
        self: &Rc<Self>,
        move_items: bool,
        parent_win: Option<&gtk4::Window>,
    ) {
        let paths = self.selected_paths();
        if paths.is_empty() {
            return;
        }
        let title = if move_items {
            "选择移动目标文件夹"
        } else {
            "选择复制目标文件夹"
        };
        let dialog = gtk4::FileDialog::builder()
            .title(title)
            .modal(true)
            .initial_folder(&gio::File::for_path(self.current_dir()))
            .build();
        let tab_weak = Rc::downgrade(self);
        dialog.select_folder(parent_win, gio::Cancellable::NONE, move |res| {
            if let Ok(folder) = res {
                if let (Some(tab), Some(dest_dir)) = (tab_weak.upgrade(), folder.path()) {
                    tab.execute_paste(paths, dest_dir, move_items);
                }
            }
        });
    }

    pub fn prompt_open_with(self: &Rc<Self>, path: PathBuf, parent_win: Option<&gtk4::Window>) {
        let (mime_desc, apps) = apps_for_file(&path);
        if apps.is_empty() {
            (self.callbacks.on_toast)("未找到可打开此类型的应用".to_string());
            return;
        }

        let dialog = new_modal_dialog("打开方式", 400, parent_win);
        let vbox = dialog_vbox();

        let file_name = path.file_name().and_then(|s| s.to_str()).unwrap_or("文件");
        let title = gtk4::Label::new(Some(&format!("选择用于打开 “{file_name}” 的应用")));
        title.set_xalign(0.0);
        title.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
        title.add_css_class("list-name");

        let sub = gtk4::Label::new(Some(&mime_desc));
        sub.set_xalign(0.0);
        sub.add_css_class("status-text");

        let list = gtk4::ListBox::new();
        list.add_css_class("open-with-list");
        list.set_selection_mode(gtk4::SelectionMode::Single);
        list.set_activate_on_single_click(false);

        for (idx, app) in apps.iter().enumerate() {
            let row_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
            row_box.set_margin_top(6);
            row_box.set_margin_bottom(6);
            row_box.set_margin_start(8);
            row_box.set_margin_end(8);

            let icon = match app.icon() {
                Some(gicon) => gtk4::Image::from_gicon(&gicon),
                None => gtk4::Image::from_icon_name("application-x-executable-symbolic"),
            };
            icon.set_pixel_size(24);
            row_box.append(&icon);

            let name = gtk4::Label::new(Some(&app.display_name()));
            name.set_xalign(0.0);
            name.set_hexpand(true);
            name.set_ellipsize(gtk4::pango::EllipsizeMode::End);
            name.add_css_class("list-name");
            row_box.append(&name);

            if idx == 0 {
                let badge = gtk4::Label::new(Some("默认"));
                badge.add_css_class("status-text");
                row_box.append(&badge);
            }

            let row = gtk4::ListBoxRow::new();
            row.set_child(Some(&row_box));
            list.append(&row);
        }
        if let Some(first) = list.row_at_index(0) {
            list.select_row(Some(&first));
        }

        let scroll = gtk4::ScrolledWindow::builder()
            .child(&list)
            .min_content_height(180)
            .max_content_height(300)
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .vscrollbar_policy(gtk4::PolicyType::Automatic)
            .build();

        let btn_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        btn_row.set_halign(gtk4::Align::End);
        let cancel_btn = gtk4::Button::with_label("取消");
        cancel_btn.add_css_class("glass-btn");
        let ok_btn = gtk4::Button::with_label("打开");
        ok_btn.add_css_class("glass-btn");
        btn_row.append(&cancel_btn);
        btn_row.append(&ok_btn);

        vbox.append(&title);
        vbox.append(&sub);
        vbox.append(&scroll);
        vbox.append(&btn_row);
        dialog.set_child(Some(&vbox));

        let apps = Rc::new(apps);
        let tab_weak = Rc::downgrade(self);
        let launch_selected = {
            let dialog = dialog.clone();
            let list = list.clone();
            let apps = apps.clone();
            let path = path.clone();
            move || {
                let idx = list.selected_row().map(|r| r.index()).unwrap_or(-1);
                if idx >= 0 {
                    if let Some(app) = apps.get(idx as usize) {
                        if let Err(e) = open_with_app(&path, app) {
                            if let Some(tab) = tab_weak.upgrade() {
                                (tab.callbacks.on_toast)(e);
                            }
                        }
                    }
                }
                dialog.close();
            }
        };

        let l1 = launch_selected.clone();
        ok_btn.connect_clicked(move |_| l1());
        let l2 = launch_selected.clone();
        list.connect_row_activated(move |_, _| l2());

        let d_cancel = dialog.clone();
        cancel_btn.connect_clicked(move |_| d_cancel.close());

        dialog.present();
        list.grab_focus();
    }

    pub fn prompt_properties(
        self: &Rc<Self>,
        paths: Vec<PathBuf>,
        parent_win: Option<&gtk4::Window>,
    ) {
        if paths.is_empty() {
            return;
        }
        let dialog = new_modal_dialog("属性", 440, parent_win);
        let vbox = dialog_vbox();

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_close = cancel.clone();
        dialog.connect_close_request(move |_| {
            cancel_close.store(true, Ordering::Relaxed);
            glib::Propagation::Proceed
        });

        let grid = gtk4::Grid::new();
        grid.set_row_spacing(8);
        grid.set_column_spacing(14);
        let mut row_idx = 0;

        let add_row = |grid: &gtk4::Grid, row: &mut i32, key: &str, value: &str| -> gtk4::Label {
            let k = gtk4::Label::new(Some(key));
            k.set_xalign(1.0);
            k.set_valign(gtk4::Align::Start);
            k.add_css_class("prop-key");
            let v = gtk4::Label::new(Some(value));
            v.set_xalign(0.0);
            v.set_hexpand(true);
            v.set_wrap(true);
            v.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
            v.set_selectable(true);
            v.add_css_class("prop-val");
            grid.attach(&k, 0, *row, 1, 1);
            grid.attach(&v, 1, *row, 1, 1);
            *row += 1;
            v
        };

        if paths.len() == 1 {
            let path = &paths[0];
            let sym_meta = fs::symlink_metadata(path).ok();
            let is_symlink = sym_meta
                .as_ref()
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false);
            let meta = if is_symlink {
                fs::metadata(path).ok().or(sym_meta)
            } else {
                sym_meta
            };
            let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| path.display().to_string());
            let ext_lower = if is_dir {
                String::new()
            } else {
                path.extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.to_ascii_lowercase())
                    .unwrap_or_default()
            };
            let kind = if is_dir {
                MediaKind::Folder
            } else {
                MediaKind::from_ext(&ext_lower)
            };

            let header = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
            let icon = gtk4::Image::from_icon_name(kind.icon_name());
            icon.set_pixel_size(40);
            icon.add_css_class(if is_dir { "folder-glyph" } else { "file-glyph" });
            let title = gtk4::Label::new(Some(&name));
            title.set_xalign(0.0);
            title.set_hexpand(true);
            title.set_wrap(true);
            title.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
            title.set_selectable(true);
            title.add_css_class("empty-state-title");
            header.append(&icon);
            header.append(&title);
            vbox.append(&header);
            vbox.append(&gtk4::Separator::new(gtk4::Orientation::Horizontal));

            let type_desc = content_type_description(path, is_dir);
            add_row(&grid, &mut row_idx, "类型", &type_desc);
            let parent_text = path
                .parent()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "/".to_string());
            add_row(&grid, &mut row_idx, "位置", &parent_text);

            let size_label = if is_dir && !is_symlink {
                let lbl = add_row(&grid, &mut row_idx, "大小", "正在计算…");
                let scan_paths = vec![path.clone()];
                let cancel_job = cancel.clone();
                let lbl_weak = lbl.downgrade();
                background(
                    move || compute_paths_stats(&scan_paths, &cancel_job),
                    move |stats| {
                        if let Some(lbl) = lbl_weak.upgrade() {
                            lbl.set_label(&format!(
                                "{}（{} 个文件，{} 个文件夹）",
                                format_size(stats.bytes),
                                stats.files,
                                stats.dirs
                            ));
                        }
                    },
                );
                Some(lbl)
            } else {
                let bytes = meta.as_ref().map(|m| m.len()).unwrap_or(0);
                let text = if bytes < 1024 {
                    format!("{bytes} B")
                } else {
                    format!("{}（{bytes} 字节）", format_size(bytes))
                };
                Some(add_row(&grid, &mut row_idx, "大小", &text))
            };
            let _ = size_label;

            let mtime_secs = meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            add_row(&grid, &mut row_idx, "修改时间", &format_mtime(mtime_secs));

            if is_symlink {
                if let Ok(target) = fs::read_link(path) {
                    add_row(
                        &grid,
                        &mut row_idx,
                        "链接目标",
                        &target.display().to_string(),
                    );
                }
            }

            #[cfg(unix)]
            let perm_label = {
                use std::os::unix::fs::PermissionsExt;
                meta.as_ref().map(|m| {
                    let mode = m.permissions().mode();
                    (
                        mode,
                        add_row(
                            &grid,
                            &mut row_idx,
                            "权限",
                            &crate::fs_ops::format_unix_mode(mode),
                        ),
                    )
                })
            };

            vbox.append(&grid);

            #[cfg(unix)]
            if !is_dir && !is_symlink {
                if let Some((mode, perm_lbl)) = perm_label {
                    vbox.append(&gtk4::Separator::new(gtk4::Orientation::Horizontal));
                    let exec_check = gtk4::CheckButton::with_label("允许作为程序执行文件");
                    exec_check.set_active((mode & 0o111) != 0);
                    let target_path = path.clone();
                    let tab_weak = Rc::downgrade(self);
                    let perm_lbl_weak = perm_lbl.downgrade();
                    exec_check.connect_toggled(move |btn| {
                        match crate::fs_ops::set_executable(&target_path, btn.is_active()) {
                            Ok(()) => {
                                use std::os::unix::fs::PermissionsExt;
                                if let (Ok(m), Some(lbl)) =
                                    (fs::metadata(&target_path), perm_lbl_weak.upgrade())
                                {
                                    lbl.set_label(&crate::fs_ops::format_unix_mode(
                                        m.permissions().mode(),
                                    ));
                                }
                            }
                            Err(e) => {
                                if let Some(tab) = tab_weak.upgrade() {
                                    (tab.callbacks.on_toast)(e);
                                }
                            }
                        }
                    });
                    vbox.append(&exec_check);
                }
            }
        } else {
            let header = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
            let icon = gtk4::Image::from_icon_name("document-properties-symbolic");
            icon.set_pixel_size(36);
            icon.add_css_class("file-glyph");
            let title = gtk4::Label::new(Some(&format!("已选择 {} 个项目", paths.len())));
            title.set_xalign(0.0);
            title.add_css_class("empty-state-title");
            header.append(&icon);
            header.append(&title);
            vbox.append(&header);
            vbox.append(&gtk4::Separator::new(gtk4::Orientation::Horizontal));

            let parent_text = paths[0]
                .parent()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "/".to_string());
            add_row(&grid, &mut row_idx, "位置", &parent_text);
            let total_lbl = add_row(&grid, &mut row_idx, "总计", "正在计算…");
            let scan_paths = paths.clone();
            let cancel_job = cancel.clone();
            let lbl_weak = total_lbl.downgrade();
            background(
                move || compute_paths_stats(&scan_paths, &cancel_job),
                move |stats| {
                    if let Some(lbl) = lbl_weak.upgrade() {
                        lbl.set_label(&format!(
                            "{}（{} 个文件，{} 个文件夹）",
                            format_size(stats.bytes),
                            stats.files,
                            stats.dirs
                        ));
                    }
                },
            );
            vbox.append(&grid);
        }

        let btn_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        btn_row.set_halign(gtk4::Align::End);
        let close_btn = gtk4::Button::with_label("关闭");
        close_btn.add_css_class("glass-btn");
        let d_close = dialog.clone();
        close_btn.connect_clicked(move |_| d_close.close());
        btn_row.append(&close_btn);
        vbox.append(&btn_row);

        dialog.set_child(Some(&vbox));
        dialog.present();
        close_btn.grab_focus();
    }
}
