# Changelog

## 0.1.3

- 修复 Antigravity 右侧 UI 插件侧栏（如 Swarm 面板、Powertools、MCP Apps 等 `plugin://` 跨源 `iframe`）不透明的问题：注入引擎现在按 `parentId` 精准识别主窗口挂载的 `plugin://` 子 iframe，并在其中注入轻量的透明样式与令牌重映射（不重复上传/插入媒体层，兼容多窗口独立配置且不污染窗口计数）。
- 同步透明化 Swarm 面板画布与卡片（`--sw-bg` / `--sw-card` / `--o2-card`），保护 `.toast`、开关圆点、滑块、选中态按钮与关系图节点等反色控件可读性；吸顶 `.header` 与 `.toolbar` 在顶部保持完全通透，向下滚动后自动平滑加深半透明磨砂底以避免与下方卡片叠字。
- 暂停（`pause`）与恢复官方外观（`restore` / `stop`）时同步清理全部 `plugin://` 子 iframe 的样式与新文档启动脚本。

## 0.1.2

- 修复打开内置浏览器侧栏（`body[data-has-browser-hole="true"]`）时中间会话主区域变纯黑的问题：在 `#root` 作用域内将 `--background` 设为透明（继续保持 `:root` 原色不被修改，不污染 `app_storage.json`），消除 `.browser-hole-opaque`、`[data-pane-id]`、`[data-split-sash]` 与分屏容器回退到实色 `--background` 的遮挡。
- 修复右侧辅助面板作为内置浏览器挖洞宿主时被误叠一层半透明底色的问题，并升级 `updateBrowserHoleClip` 优先精确抠除 `[data-browser-hole]` 视口区域、配合 `ResizeObserver` 随分栏拖拽实时更新。

## 0.1.1

- 修复会话窗口 Markdown 代码块（含顶部语言栏与复制按钮）外层出现直角黑框与高不透明底色的问题：外层 `<pre>` 改为透明，仅内层圆角代码卡片跟随「卡片不透明度」单层着色。
- 修复 `build.rs` 在 Windows CI（CRLF 检出）下读取 `src/main/payload.ts` 时换行符不一致导致单测失败与修订哈希漂移的问题。

## 0.1.0

- 初始版本：适配 Antigravity Desktop（Windows / Electron 44 / Hub UI）。
- 实现 Background Studio 协议 2 纯 Rust 无界面 worker，支持图片与视频（64 MB 分块 Blob 上传）、热更新、自动托管与多窗口独立背景（`perWindowMedia`）。
- 进程扫描与重启自动排除 `sidecar_sdk`（`RunAsNode`）进程；页面过滤通过本机回环 URL 与 Hub DOM/bridge 探针双重校验。
- 样式注入保留 `:root` 原版变量，支持深浅主题实时跟随、主页/会话页独立强度及内置浏览器挖洞避让。
