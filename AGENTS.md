# hfile 项目指南

hfile 是独立的 Rust + GTK4 文件管理器，主要面向 Ubuntu GNOME X11。运行 `hfile [目录]`，无参数启动主窗口默认恢复上次会话，指定目录或 `--new-window` 打开临时窗口。核心体验是快速启动、大图目录流畅滚动、视频悬停预览和空格 Quick Look。

## 必须遵守

- **图片、视频预览和交互流畅度优先。** 以着色器缓存命中后新进程约 100 ms 出窗为优化参考，首次编译单独测量。常驻 RSS 30–50 MiB 不是验收硬门槛。不得为压低 RSS 强制使用 Cairo、禁用 GPU 渲染或强制视频软解。尊重用户显式设置的渲染器，不写死显卡或解码器。
- **应用数据严格收口。** 配置、缩略图和视频预览条只放在 `~/.hfile/`（可用 `$HFILE_HOME` 覆盖），不得向浏览目录或 `~/.cache/thumbnails` 写缓存。
- **第三方缓存优先用原生机制重定向。** GPU 缓存放在 `cache/gpu/`，由驱动管理。无法简洁隔离时尊重系统默认行为，不为零外部写入禁用缓存或引入复杂机制。启动终端和外部应用时还原 hfile 覆盖的环境变量。
- **不接管系统文件管理器。** 仅安装 `~/.local/bin/hfile` 和 `~/.local/share/applications/hfile.desktop`，不改 `inode/directory` 默认关联，不注册 D-Bus `FileManager1`。不实现向外部应用拖出文件（XDnD source）。
- **主题只作用于本应用。** `theme` 默认为 `light`，可切换为 `dark`。两套配色共用布局，菜单、预览和失焦窗口都要可读，不修改 GNOME 全局设置。

## 代码索引

| 入口 | 职责 |
| --- | --- |
| [src/main.rs](src/main.rs) · [src/config.rs](src/config.rs) | CLI、GTK 启动、渲染与主题选择、配置持久化及缓存根目录 |
| [src/ui/window.rs](src/ui/window.rs) · [src/ui/history_buttons.rs](src/ui/history_buttons.rs) | 居中标签栏、按需恢复收藏标签（`pinned_paths`）、设置菜单、快捷键、鼠标侧键（GTK 4.14 X11 事件处理）、Toast、Quick Look 入口 |
| [src/tab_groups.rs](src/tab_groups.rs) · [src/ui/window/strip.rs](src/ui/window/strip.rs) · [slide.rs](src/ui/window/strip/slide.rs) | 标签拖动、排序、分组与按住滑选；收藏组按 `pinned_paths` 顺序保存，普通组按会话中的普通标签顺序保存 |
| [src/session.rs](src/session.rs) · [src/ui/window/workspace.rs](src/ui/window/workspace.rs) | 主窗口独占锁、会话快照、懒加载与撤销关闭；待恢复标签算工作标签，未访问的收藏入口不算 |
| [src/ui/tab.rs](src/ui/tab.rs) · [src/model.rs](src/model.rs) | 导航、过滤、选择、右键菜单、网格/列表复用、视口调度、悬停和文件项模型 |
| [src/ui/tab/dialogs.rs](src/ui/tab/dialogs.rs) | 新建文档、永久删除确认、解压缩/密码输入、压缩、移动/复制到、打开方式与文件属性对话框 |
| [src/ui/tab/grid_zoom.rs](src/ui/tab/grid_zoom.rs) | 网格缩放：普通尺寸按像素步进，大图按列数缩放到单列；按卡片实际宽度请求清晰度 |
| [src/ui/tab/folder_peek.rs](src/ui/tab/folder_peek.rs) | 网格与列表共用的文件夹悬停浮层、可调延迟、独立滚动视口、移出取消及缩略图复用 |
| [src/thumb.rs](src/thumb.rs) | LIFO 工作队列、图片缩放、FFmpeg 抽帧、取消、HTH/HTS 磁盘缓存与裁剪 |
| [src/ui/mod.rs](src/ui/mod.rs) · [assets/style.css](assets/style.css) | 共享状态、内存 LRU、后台结果回传、动态透明度与共用样式；配色见 [light.css](assets/light.css) / [dark.css](assets/dark.css) |
| [src/ui/quicklook.rs](src/ui/quicklook.rs) | 窗口内浮层、原图解码与缩放、GTK/GStreamer 视频播放、文本预览 |
| [src/fs_ops.rs](src/fs_ops.rs) · [src/archive.rs](src/archive.rs) | 目录扫描、自然排序、文件与权限操作、应用关联、目录统计、压缩/智能解压、剪贴板格式与终端启动 |
| [Cargo.toml](Cargo.toml) · [install.sh](install.sh) | 依赖、Release 配置、Ubuntu 运行库探测、用户级安装及 Dock 新建窗口动作 |

## 开发与验证

- 在项目根目录执行 `cargo fmt --check`。GTK 4.14+ 开发依赖可用时，运行 `cargo test --release --locked` 和 `cargo build --release --locked`。仅在需要安装时执行 `./install.sh`；缺少 `gtk4.pc` 时，脚本可用本机已安装的 Ubuntu 运行库临时构建，不改系统软件源。
- **性能改动**：用 Release 版和同一批大图、相同窗口尺寸及滚动路径对比，区分冷缓存和热缓存。记录实际渲染器、帧间隔 P95 和 RSS；视频硬解以实际解码器和播放进度为准，不以显卡型号或插件已安装代替验证。
- **缩略图改动**：GTK 的 `bind` 不等于可见。只为进入视口的项提交任务，移出或解绑时取消；目录任务按标签页隔离。验证滚动、缩放、切换标签页后无错图，视频播放等无关重绘不重复扫描视口。
- **界面改动**：反复打开设置菜单并交替使用勾选框和 `Ctrl+H`，确认状态同步且无 GTK Critical。修改预览时检查悬停移出取消、空格开关、方向键切换与关闭后停止播放。
- **测试隔离**：用独立临时目录分别存放 `$HFILE_HOME` 和测试媒体，文件操作仅用临时样本。浏览测试前后比对媒体目录和 `~/.cache/thumbnails`；安装前后用 `xdg-mime query default inode/directory` 确认默认关联未变。测试结束清理临时进程和目录。
