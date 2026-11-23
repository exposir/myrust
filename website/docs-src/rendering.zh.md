MyRust 按需渲染：构建帧、布局、绘制到 `DisplayList`，再由宿主呈现。没有 retained render graph。

## Native presentation

原生窗口通过同一套共享 GPU 场景层呈现，后端有三个：Linux 走 EGL/GL，macOS 走 Metal，Windows 保留 wgpu（DX12）。三个后端都画相同的 `DisplayList` 实例：每条命令一个 instanced quad，由固定 shader 计算圆角矩形、1px 边框、渐变、条纹、阴影、hole 与图集/图像覆盖。批次按 scissor 与图像切分；effect 批次走 backdrop 的 down/blur 管线。字形由平台文字引擎光栅化并缓存进 mask atlas，图像进入按内容版本索引的纹理 cache。Linux 默认的 EGL 路径渲染到离屏 pbuffer，再把帧复制到 softbuffer 窗口；`MYRUST_GL_WINDOW_SURFACE=1` 改为请求真正的 EGL window surface 并用 `eglSwapBuffers` 上屏（已在 Xvfb 验证，真实桌面验证待做）。后端初始化失败、运行中丢失表面或设置 `NO_GPU=1` 时，窗口回退到 CPU 光栅 + softbuffer。`myrust-core` 的 `gpu` 是默认特性；关闭它或 `myrust-ui` 的 `gpu` 特性时只编译 CPU 路径。Windows 的 wgpu 是兼容后端：它能画的命令照画，画不了的计入 unsupported，不整帧失败。

文本由平台文字引擎只整形一次成共享的 `TextLayout`：Linux 用 Pango/Cairo，macOS 用 CoreText，wasm 用浏览器 OffscreenCanvas，portable 的 rustybuzz/ab_glyph 作为确定性测试/Windows 回退。OpenType 字距/连字、bidi run、cluster 到 UTF-8 字节映射与逐 glyph 字体回退生成带位置的 glyph id，CPU rasterizer 与 GPU mask atlas 都画这一份结果。换行、对齐、光标位置与选区几何走同一份布局，damage 差分使用它的视觉内容宽度和行数，不再维护另一套字符近似。同一 shaped run 内的字形可按平台引擎语义合并成一张覆盖率 mask 再合成。布局缓存有上限，key 含引擎 generation、字体栈与样式；加载新字体后缓存失效并重绘。

离屏 renderer 的导出同样按平台拆分。Windows 上 `WgpuRenderer`、`GpuInfo`、`GpuScene` 可用，`RendererKind::Auto`/`Wgpu` 走 wgpu；Linux、macOS 与 wasm 不再导出这些类型，`create_renderer(RendererKind::Auto)` 直接返回 software renderer、不探测 GPU，`RendererKind::Wgpu` 返回 `RenderError::BackendUnavailable` 并说明平台后端。`capture_gpu` 签名保留，在非 Windows 返回 `Ok(None)`。原生窗口不经过 `create_renderer`：它们直接选择 GL 或 Metal presenter，因此 `App::native_ui_backend` 仍报告 `gl`/`metal`，只有呈现初始化失败才回退 `software`。

CPU 回退路径仍可单独使用：

```rust
let frame = ui.render(Size::new(960.0, 540.0))?;
let pixels = myrust_core::ui::CpuRasterizer::rasterize(
    &frame.display,
    myrust_core::ui::RenderSize::new(960, 540),
    myrust_core::ui::Theme::dark().background,
)?;
```

## Damage

GPU 呈现保留一张持久 front texture（挂在 FBO 上）。它逐帧比较相邻 `DisplayList`（命令、transform 与 scissor 都相同才算未变），把变化区域合并成最多 8 个互不相交的矩形，只在这些矩形内用 scissor 重放，再把 front texture blit 到窗口。变化超过半帧或窗口尺寸变化时整帧重绘。display list 未变化时零 draw call；原生 presenter 也不再 blit，网页 presenter 在 `requestAnimationFrame` tick 内同样跳过。mask atlas、渐变 LUT 或按字节限额回收的图像 cache 在帧内重置时整帧重发一次；重发后仍不够用时回退 CPU 呈现。图像 cache key 包含 source id 与内容版本，source id 不变而像素变化时仍会正确 damage。`MYRUST_GPU_DEBUG=1` 打印所选后端与每帧 damage；wasm 构建把 damage 计数作为 debug hook 暴露给 functional 套件。

## Frame pacing

帧由宿主输入与 `needs_animation_frame` 驱动。消费输入时 `NativeUi::render` 最多运行两次 build pass，使一次点击可在同一个宿主帧内更新状态并绘制。它不启动 timer，也不拥有 vsync 循环。

`FrameStats` 报告上一帧生产的 `layout_ms`、`paint_ms`、`total_ms`；不包含 softbuffer/GPU 呈现或宿主 compositor。`needs_animation_frame` 是 best-effort：native window loop 决定唤醒，隐藏窗口可能停止。网页宿主只在输入到达或有动画帧到期时通过 `requestAnimationFrame` 请求下一帧，不做固定 timer 轮询。`MYRUST_UNCAPPED=1` 让原生宿主在动画活跃时立即唤醒，而不是等动画 deadline。

CPU rasterizer 对固定命令列表与字体是确定性的。它复用有上限的 glyph bitmap cache，可通过 `glyph_cache_stats` 与 `set_glyph_cache_enabled` 查询和开关；`CpuFrame::rasterize_damaged` 基于上一帧只重绘 damage 矩形，尺寸变化或整帧 damage 时回退到 `CpuRasterizer::rasterize`。它画的是与 GPU 路径相同的 shaped glyph run 和相同的 run 合并覆盖率；GPU atlas 以 face id、glyph id、设备字号与合成加粗档位作为 key。解码后的图像在 CPU 上用双线性采样与 alpha blending 绘制，在 GPU 上走内容版本化的纹理 cache；PNG/JPEG/WebP 解码通过 `image-decode` 按需启用。离屏 GPU renderer 用于测试与工具，不是公开 render graph。

没有公开 FPS counter、vsync 控制、triple buffering 策略或 frame-deadline API。使用 `FrameStats` 加宿主测量；动画时间不能假设固定刷新率。

## Debug switches

- `NO_GPU=1` 强制 CPU 光栅 + softbuffer。
- `MYRUST_GL_DEBUG=1` 打印 GL/EGL presenter 诊断；`MYRUST_GL_WINDOW_SURFACE=1` 改用 EGL window surface，而不是 pbuffer 回读。
- `MYRUST_GPU_DEBUG=1` 打印所选后端与每帧 damage。
- `MYRUST_METAL_DEBUG=1` 把 Metal presenter 启动、scene hole 数、transaction 选择和帧耗时打到 stderr。`MYRUST_METAL_DUMP=/path/front.ppm` 在每次渲染后写出持久 front texture；扩展名为 `.pam` 时写带 alpha 的 RGBA（hole 为 `(0,0,0,0)`）。`MYRUST_METAL_MAX_DRAWABLES=1..3` 降低 drawable 数量用于压力测试。
- `MYRUST_UNCAPPED=1` 让动画中的原生窗口立即请求下一帧，而不是等动画 deadline。
- `MYRUST_FRAME_STATS` 报告桌面帧与 glyph cache 耗时；`MYRUST_REDUCE_MOTION` 是 `Context` 读取的 reduce-motion 策略。
