Browsers are an architectural boundary, not a supported MyRust target. The documentation site has a wasm demo for UI previews, but MyRust windows, WebView content, app lifecycle and platform integrations are native-only.

`myrust-ui` itself is platform-neutral and can be compiled to `wasm32-unknown-unknown`; that is what powers `/docs-demo`. It is not a browser application runtime.

## What works

The UI crate's layout, widgets and `DisplayList` compile to wasm. The wasm module is built with wasm-bindgen; `demo.js` is only the host bridge: canvas sizing, pointer/key/wheel/text events, a hidden textarea for IME and clipboard, drag-and-drop files, DPR/resize, `requestAnimationFrame`, and WebGL context loss/restore. Every paint instruction runs inside Rust. On WebGL 2 the shared GL renderer attaches to the canvas (one instanced quad per command, the same instance layout as native GL/Metal) and keeps a persistent front texture for damage. Without WebGL 2, or with `?renderer=cpu`, Rust rasterizes with `CpuRasterizer` and the host only calls `putImageData`.

This proves the immediate-mode UI core can run in a browser via a custom host. It does not provide a MyRust window, router/native app lifecycle, WebView IPC, filesystem, menu/tray, accessibility bridge or OS integrations.

The wasm host does supply IME composition through the hidden textarea. Native windows do not: tao 0.37 exposes no preedit stream on Linux, macOS or Windows. `UiEvent::CompositionStart/Update/Commit` remains the portable host boundary.

## What does not

The browser renderer lives in `myrust-ui` (`gpu/gl/web.rs`) and the wasm glue in `demo-wasm`, not in `myrust-core`; `myrust-core` still has no canvas integration, browser event loop or WebAssembly app target. The Windows wgpu compatibility backend is not wired to a browser surface.

No MyRust app can be shipped as a web page today. The docs demo is a purpose-built raw ABI plus a display-list replay, not the native runtime compiled for the web.

## Size

The current docs demo is about 3.9 MB of wasm plus roughly 58 KB of wasm-bindgen glue before transfer compression; the build also emits gzip and brotli sizes. This is a docs artifact, not a minimal application bundle; no tree-shaking, compression policy or startup benchmark is published.

## Under the hood

The wasm module exports the wasm-bindgen surface (`demo_web_init`, `demo_web_resize`, input forwarding and debug probes) plus a raw export view used by the trace hooks. Text measurement and shaping run inside Rust through the wasm CanvasEngine (OffscreenCanvas `measureText` plus per-cluster `fillText` into a glyph atlas); the host does not measure text. `?renderer=cpu` forces the Rust CPU path.

For browser content, use a WebView window backed by the system engine. For a real browser-first app, use a JS/WebGL stack; MyRust native UI is not that stack.
