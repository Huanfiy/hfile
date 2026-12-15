# hfile

hfile 是用 Rust 和 GTK4 编写的 Linux 文件管理器，适合快速浏览大量图片和视频。它作为独立应用运行，不替换系统默认文件管理器。

- **按需加载缩略图**：优先解码滚入视口的文件。鼠标停在视频上即可预览多个时间点的画面。
- **空格预览**：不离开当前目录即可查看原图、播放视频或阅读文本，用左右方向键切换文件。
- **多标签浏览**：每个标签页独立保存导航历史，支持鼠标侧键、网格与列表视图、浅色与深色主题、可调透明度。

## 安装

主要在 Ubuntu 24.04、GNOME X11 环境测试。构建需要较新的稳定版 Rust、Cargo、`pkg-config`、GTK 4.14 及以上版本的开发库和 X11 开发库。视频缩略图使用 FFmpeg 和 FFprobe；视频播放需要 GTK4 的 GStreamer 媒体后端及相应解码器。

```bash
git clone https://github.com/Huanfiy/hfile.git
cd hfile
./install.sh
~/.local/bin/hfile ~/Pictures
```

安装脚本会编译 Release 版并写入 `~/.local/bin/hfile` 和 `~/.local/share/applications/hfile.desktop`。桌面图标引用仓库中的 `assets/hfile.svg`，移动仓库后请重新运行安装脚本。

如果 `~/.local/bin` 已加入 `PATH`，可直接运行 `hfile` 打开主目录，或用 `hfile .` 浏览当前目录。

## 常用操作

| 操作 | 快捷键 |
| --- | --- |
| 预览 / 切换 / 退出 | `Space` / `←` `→` / `Esc` |
| 新建 / 关闭 / 切换标签页 | `Ctrl+T` / `Ctrl+W` / `Ctrl+Tab` |
| 后退 / 前进 / 上级目录 | `Alt+←` / `Alt+→` / `Alt+↑` |
| 编辑路径 / 过滤当前目录 | `Ctrl+L` / `Ctrl+F` |
| 切换隐藏文件可见性 | `Ctrl+H` |
| 调整网格缩略图大小 | `Ctrl+滚轮` |
| 复制路径 / 打开终端 | `Ctrl+Shift+C` / `F4` |

## 配置与缓存

默认配置为 `~/.hfile/config.toml`，预览缓存位于 `~/.hfile/cache/`。hfile 不在浏览目录或 `~/.cache/thumbnails` 中生成缩略图。可用 `HFILE_HOME` 指定其他存储目录。

## 许可证

[MIT](LICENSE)
