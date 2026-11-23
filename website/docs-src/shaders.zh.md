MyRust 内置固定 shader，但不暴露 shading language、shader compiler、GPU pipeline 对象或自定义逐像素效果。绘制仍是 `DisplayList`；CPU rasterizer 绘制同一套几何，GPU 场景渲染器（GL/EGL、Metal 与 Windows 的 wgpu 兼容路径）通过同一份实例布局消费固定命令子集。

最接近的替代是 `DrawCommand` 的 gradient、rounded rect、circle、line、SVG path、text，以及调用方组合的 `Color` 混合。逐像素效果需要调用方图像缓冲和 `myrust-ui` 之外的 renderer。

## Text, paths and icons

文字、SVG path 与 icon glyph 没有调用方可控的 shader。`text` 由平台文字引擎（Pango、CoreText、Canvas 或 Portable）整形并光栅化，上传到 glyph atlas 后由固定场景 shader 采样；`DrawCommand::SvgPath`、`icon` 先光栅化成覆盖率 mask 再进 GPU。颜色已写入命令。

## Effects on elements

没有公开的元素效果 shader：glow、refraction、distortion、noise 或自定义 mask 都不存在。唯一内置效果是 backdrop blur：GPU pass 先复制 backdrop 区域，按通道做方块平均 downsample，再按 8bit/通道做行 blur、列 blur，最后为该 effect 批次合成。drop shadow 仍是 `DrawCommand` 的 shadow 实例，不是 shader surface。

## The backdrop

backdrop blur 是一个按矩形作用的 `DisplayList::BackdropBlur` 批次，采样持久 front texture，而不是桌面。窗口可通过 `WindowConfig::vibrancy` 请求平台 vibrancy，但 UI 内容不能采样或着色 native 窗口之后的桌面。Windows 的 wgpu 兼容路径把 backdrop 批次计入 unsupported，而不是画一个错误近似。

## The language

MyRust 没有 shader 编写语言、函数库、include resolver 或 hot reload。内部 shader 源是 GL/WebGL2 的 GLSL、Metal 的 MSL 与 Windows wgpu 的 WGSL；它们是实现细节，不是公开 shader surface。

## Uniforms

没有 uniform、uniform buffer、binding、texture 或 `DrawCommand` 固定字段之外的逐 draw 参数。动画标量的调用方必须每帧重建颜色/几何。

## Images

`ImageData`/`image` 把解码 RGBA8 放进单条 image command。CPU presenter 做双线性采样；GPU presenter 上传按内容版本索引的 `RGBA8` 或不透明灰度 `R8` 纹理，并通过共享场景 shader 采样（glyph atlas 用 NEAREST，图像用过滤采样）。该 sampler 是固定实现，不是公开自定义 shader surface。

## Errors and cost

没有公开 shader compiler、reflection、pipeline cache、compile error 类型或 GPU timing API。各后端内嵌 shader 源，在后端初始化时编译（GL/WebGL2 用 GLSL，Metal 用 MSL，wgpu 用 WGSL）；编译失败变成后端初始化错误。成本是 CPU 光栅化加内部 GPU 工作；失败表现为 `RasterError`/`RenderError`，不是 shader 诊断。

真正 shader API 需要公开 pipeline/effect 抽象、GPU 资源所有权、shader 错误报告、跨后端 binding 与 wasm/WebGL 对齐。这些都未提供。
