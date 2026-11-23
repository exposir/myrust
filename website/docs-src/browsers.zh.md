Browsers 是架构边界，不是受支持的 MyRust 目标。文档站有用于 UI 预览的 wasm demo，但 MyRust 窗口、WebView 内容、app 生命周期与平台集成都是 native-only。

`myrust-ui` 本身平台无关，可编译到 `wasm32-unknown-unknown`；这正是 `/docs-demo` 的基础。它不是浏览器应用 runtime。

## What works

UI crate 的布局、控件与 `DisplayList` 可编译到 wasm。wasm 模块用 wasm-bindgen 构建；`demo.js` 只做宿主桥：canvas 尺寸、pointer/key/wheel/text 事件、隐藏 textarea 的 IME 与剪贴板、拖放文件、DPR/resize、`requestAnimationFrame`，以及 WebGL context lost/restore。所有绘制指令都在 Rust 里执行。有 WebGL 2 时共享 GL renderer 直接绑定 canvas（每条命令一个 instanced quad，实例布局与原生 GL/Metal 相同），并保留持久 front texture 做 damage。没有 WebGL 2 或指定 `?renderer=cpu` 时由 Rust 的 `CpuRasterizer` 光栅化，宿主只调用 `putImageData`。

这证明 immediate-mode UI core 可经自定义宿主在浏览器运行；不提供 MyRust 窗口、router/native app 生命周期、WebView IPC、文件系统、菜单/tray、无障碍桥或 OS 集成。

wasm 宿主通过 hidden textarea 提供 IME composition；native 窗口没有：tao 0.37 在 Linux、macOS、Windows 都不提供 preedit 流。可移植的宿主边界仍是 `UiEvent::CompositionStart/Update/Commit`。

## What does not

浏览器 renderer 位于 `myrust-ui`（`gpu/gl/web.rs`），wasm glue 位于 `demo-wasm`，都不属于 `myrust-core`；`myrust-core` 仍没有 canvas 集成、浏览器 event loop 或 WebAssembly app target。Windows 的 wgpu 兼容后端没有接到浏览器 surface。

今天没有 MyRust app 能作为网页发布。文档 demo 是专用 raw ABI + CPU raster 上传，不是把 native runtime 编译到 Web。

## Size

当前 docs demo 约 3.9 MB wasm 加约 58 KB wasm-bindgen glue（传输压缩前）；构建同时输出 gzip 与 brotli 体积。这是文档产物，不是最小应用 bundle；没有发布 tree-shaking、压缩策略或启动基准。

## Under the hood

wasm 模块导出 wasm-bindgen 界面（`demo_web_init`、`demo_web_resize`、输入转发与 debug probe），以及 trace hook 用的 raw export view。文本测量与整形都在 Rust 内由 wasm CanvasEngine 完成（OffscreenCanvas `measureText`，逐簇 `fillText` 进 glyph atlas）；宿主不测量文本。`?renderer=cpu` 强制走 Rust CPU 路径。

浏览器内容请使用系统引擎驱动的 WebView 窗口。真正 browser-first 应用应使用 JS/WebGL 技术栈；MyRust native UI 不是该技术栈。
