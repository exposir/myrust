import init, {
  __myrust_raw_exports,
  demo_web_atlas_resets,
  demo_web_atlas_debug,
  demo_web_backend,
  demo_web_debug_instances_len,
  demo_web_debug_instances_ptr,
  demo_web_debug_pixel,
  demo_web_damage_frames,
  demo_web_damage_height,
  demo_web_damage_pixels,
  demo_web_damage_rects,
  demo_web_damage_width,
  demo_web_damage_x,
  demo_web_damage_y,
  demo_web_draw_calls,
  demo_web_empty_damage_frames,
  demo_web_frames,
  demo_web_init,
  demo_web_peak_damage_pixels,
  demo_web_resize,
  demo_web_total_damage_pixels,
  demo_web_total_damage_rects,
  demo_web_total_draw_calls,
} from "./demo_glue.js?v=130a38cbcc";

// The browser owns only the surface: canvas size, input events, IME,
// clipboard, files, requestAnimationFrame and context loss. Every paint
// instruction is executed inside demo.wasm, either by GlRenderer on WebGL2 or
// by CpuRasterizer followed by putImageData. The serialized command buffer is
// parsed below only for the functional suite's geometry trace.
(function () {
  "use strict";
  var canvas = document.getElementById("canvas");
  var title = document.getElementById("title");
  var query = new URLSearchParams(location.search);
  var requestedRenderer = query.get("renderer");
  var forcedCpu = requestedRenderer === "canvas" || requestedRenderer === "cpu";
  var disabledDemo = query.get("disabled") === "1";
  var wasm = null;
  var contextLost = false;
  var wantsFrame = false;
  var drawRequested = true;
  var frameTimer = null;
  var lastTextActive = false;

  var slug = query.get("demo") || "tabs";
  var demoIds = { tabs: 0, markdown: 1, views: 2, layout: 3, text: 4, styling: 5, input: 6, "drag-and-drop": 7, "pages-and-navigation": 8, overlays: 9, accessibility: 10, "right-to-left": 11, languages: 12, "drawing-and-animation": 13, transitions: 14, motion: 15, transforms: 16, "custom-widgets": 17, "windows-with-native-ui": 18, testing: 19, inspector: 20, rendering: 21, migration: 22, performance: 23, button: 24, link: 25, "menu-button": 26, "context-menu": 27, toggle: 28, "segmented-control": 29, toolbar: 30, checkbox: 31, switch: 32, radio: 33, select: 34, slider: 35, "range-slider": 36, stepper: 37, rating: 38, "text-input": 39, "text-input-primitives": 40, "number-input": 41, "decimal-input": 42, "search-field": 43, combobox: 44, autocomplete: 45, "token-field": 46, "editable-text": 47, "find-bar": 48, "rich-text-editor": 49, "code-editor": 50, "diff-viewer": 51, calendar: 52, "date-input": 53, "time-input": 54, "color-picker": 55, list: 56, table: 57, tree: 58, outline: 59, "grid-view": 60, "scroll-view": 61, grid: 62, "split-view": 63, collapsible: 64, accordion: 65, form: 66, sidebar: 67, breadcrumbs: 68, "back-and-forward-buttons": 69, dialog: 70, "alert-dialog": 71, popover: 72, tooltip: 73, toast: 74, "progress-bar": 75, spinner: 76, meter: 77, badge: 78, charts: 79, image: 80, icon: 81, avatar: 82, showcase: 83, 2048: 84, snake: 85, tetris: 86, flagship: 87 };
  var labels = { tabs: "Tabs", markdown: "Markdown", views: "Views", layout: "Layout", text: "Text", styling: "Styling and themes", input: "Input", "drag-and-drop": "Drag and drop", "pages-and-navigation": "Pages and navigation", overlays: "Overlays", accessibility: "Accessibility", "right-to-left": "Right to left", languages: "Languages", "drawing-and-animation": "Drawing and animation", transitions: "Transitions", motion: "Motion", transforms: "Transforms", "custom-widgets": "Custom widgets", "windows-with-native-ui": "Windows with native UI", testing: "Testing", inspector: "Inspector", rendering: "Rendering", migration: "Migration", performance: "Performance", button: "Button", link: "Link", "menu-button": "Menu button", "context-menu": "Context menu", toggle: "Toggle", "segmented-control": "Segmented control", toolbar: "Toolbar", checkbox: "Checkbox", switch: "Switch", radio: "Radio", select: "Select", slider: "Slider", "range-slider": "Range slider", stepper: "Stepper", rating: "Rating", "text-input": "Text input", "text-input-primitives": "Text-input primitives", "number-input": "Number input", "decimal-input": "Decimal input", "search-field": "Search field", combobox: "Combobox", autocomplete: "Autocomplete", "token-field": "Token field", "editable-text": "Editable text", "find-bar": "Find bar", "rich-text-editor": "Rich text editor", "code-editor": "Code editor", "diff-viewer": "Diff viewer", calendar: "Calendar", "date-input": "Date input", "time-input": "Time input", "color-picker": "Color picker", list: "List", table: "Table", tree: "Tree", outline: "Outline", "grid-view": "Grid view", "scroll-view": "Scroll view", grid: "Grid", "split-view": "Split view", collapsible: "Collapsible", accordion: "Accordion", form: "Form", sidebar: "Sidebar", breadcrumbs: "Breadcrumbs", "back-and-forward-buttons": "Back and forward buttons", dialog: "Dialog", "alert-dialog": "Alert dialog", popover: "Popover", tooltip: "Tooltip", toast: "Toast", "progress-bar": "Progress bar", spinner: "Spinner", meter: "Meter", badge: "Badge", charts: "Charts", image: "Image", icon: "Icon", avatar: "Avatar", showcase: "Showcase", 2048: "2048", snake: "Snake", tetris: "Tetris", flagship: "Flagship" };
  var slugId = demoIds[slug] !== undefined ? demoIds[slug] : 0;
  var name = labels[slug] || labels.tabs;

  document.querySelector(".titlebar").style.display = "none";
  document.body.style.padding = "0";
  document.querySelector(".window").style.border = "0";
  document.querySelector(".window").style.borderRadius = "0";
  document.querySelector(".window").style.boxShadow = "none";
  document.body.style.background = "#ffffff";
  document.documentElement.style.background = "#ffffff";
  document.querySelector(".window").style.background = "#ffffff";
  title.textContent = name + " · MyRust UI";
  document.title = name + " · MyRust UI demo";

  // The textarea is the browser's input surface, not a renderer. It lets an
  // input method compose at the wasm caret and keeps clipboard events.
  var input = document.createElement("textarea");
  ["autocomplete|off", "autocorrect|off", "autocapitalize|off",
   "spellcheck|false", "inputmode|none"].forEach(function (pair) {
    var parts = pair.split("|");
    input.setAttribute(parts[0], parts[1]);
  });
  input.setAttribute("aria-label", "MyRust UI text input");
  input.style.cssText =
    "position:fixed;left:0;top:0;width:1px;height:16px;padding:0;margin:0;" +
    "border:0;outline:0;background:transparent;color:transparent;" +
    "caret-color:transparent;resize:none;overflow:hidden;white-space:pre;" +
    "z-index:10;opacity:0;font:16px/1 system-ui,sans-serif;";
  canvas.parentNode.appendChild(input);

  function focusDemo() {
    if (document.activeElement === input) return;
    try { input.focus({ preventScroll: true }); } catch (error) { input.focus(); }
  }
  window.__demoFocus = focusDemo;
  input.addEventListener("focus", function () { canvas.setAttribute("data-focus", "true"); });
  input.addEventListener("blur", function () { canvas.setAttribute("data-focus", "false"); });

  function pixelSize() {
    var dpr = Math.min(window.devicePixelRatio || 1, 3);
    return {
      width: Math.max(1, Math.round(canvas.clientWidth * dpr)),
      height: Math.max(1, Math.round(canvas.clientHeight * dpr)),
      dpr: dpr,
    };
  }

  function attach(forceCpu) {
    var size = pixelSize();
    canvas.width = size.width;
    canvas.height = size.height;
    var backend = demo_web_init(canvas, forceCpu, size.width, size.height, size.dpr);
    window.__demoGl = backend === 1;
    window.__demoBackend = backend === 1 ? "rust-webgl2" : backend === 2 ? "rust-cpu" : "failed";
    window.__demoDrawCalls = demo_web_draw_calls();
    syncDamageStats();
    return backend;
  }

  function syncDamageStats() {
    window.__demoDamage = {
      rects: demo_web_damage_rects(),
      pixels: demo_web_damage_pixels(),
      x: demo_web_damage_x(),
      y: demo_web_damage_y(),
      width: demo_web_damage_width(),
      height: demo_web_damage_height(),
      frames: demo_web_frames(),
      damageFrames: demo_web_damage_frames(),
      emptyFrames: demo_web_empty_damage_frames(),
      totalDrawCalls: demo_web_total_draw_calls(),
      totalDamageRects: demo_web_total_damage_rects(),
      totalDamagePixels: demo_web_total_damage_pixels(),
      peakPixels: demo_web_peak_damage_pixels(),
      atlasResets: demo_web_atlas_resets(),
      atlasAlloc: [
        demo_web_atlas_debug(0), demo_web_atlas_debug(1), demo_web_atlas_debug(2),
        demo_web_atlas_debug(3), demo_web_atlas_debug(4),
      ],
    };
  }

  function resize() {
    if (!wasm) return;
    var size = pixelSize();
    canvas.width = size.width;
    canvas.height = size.height;
    var backend = demo_web_backend();
    if (backend === 0) attach(forcedCpu);
    else demo_web_resize(size.width, size.height, size.dpr);
    requestDraw();
  }

  function requestDraw() {
    drawRequested = true;
    armFrameFallback();
  }

  // requestAnimationFrame is the normal clock. A background tab can throttle
  // it to about 1 Hz, which would stall a hover delay even though the page is
  // otherwise idle. The timer exists only while a frame is owed and stops as
  // soon as the UI settles, so a static page still polls nothing.
  function armFrameFallback() {
    if (frameTimer !== null || (!wantsFrame && !drawRequested)) return;
    frameTimer = setTimeout(function () {
      frameTimer = null;
      pump();
    }, 50);
  }

  // Read only the command stream for tests. Drawing already happened in
  // wasm; this parser never touches the canvas.
  var utf8 = new TextDecoder();
  function traceCommands(bytes, dpr) {
    var view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
    var offset = 0;
    var commands = [];
    var transform = [dpr, 0, 0, dpr, 0, 0];
    var stack = [];
    function f32() { var v = view.getFloat32(offset, true); offset += 4; return v; }
    function u16() { var v = view.getUint16(offset, true); offset += 2; return v; }
    function u32() { var v = view.getUint32(offset, true); offset += 4; return v; }
    function u64() {
      var v = view.getUint32(offset, true) + view.getUint32(offset + 4, true) * 0x100000000;
      offset += 8;
      return v;
    }
    function color() {
      var c = [bytes[offset], bytes[offset + 1], bytes[offset + 2], bytes[offset + 3]];
      offset += 4;
      return c;
    }
    function string() {
      var length = u32();
      var value = utf8.decode(bytes.subarray(offset, offset + length));
      offset += length;
      return value;
    }
    function multiply(a, b) {
      return [
        a[0] * b[0] + a[2] * b[1],
        a[1] * b[0] + a[3] * b[1],
        a[0] * b[2] + a[2] * b[3],
        a[1] * b[2] + a[3] * b[3],
        a[0] * b[4] + a[2] * b[5] + a[4],
        a[1] * b[4] + a[3] * b[5] + a[5],
      ];
    }
    while (offset < bytes.length) {
      var tag = bytes[offset++];
      if (tag === 0) {
        commands.push({ t: "Rect", raw: [f32(), f32(), f32(), f32()], ctm: transform.slice(), color: color() });
      } else if (tag === 1) {
        var rounded = [f32(), f32(), f32(), f32()];
        var rrRadii = [];
        for (var radius = 0; radius < 4; radius++) rrRadii.push(f32());
        commands.push({ t: "RR", raw: rounded, radii: rrRadii, ctm: transform.slice(), color: color() });
      } else if (tag === 2) {
        commands.push({ t: "Circle", raw: [f32(), f32(), f32()], ctm: transform.slice(), color: color() });
      } else if (tag === 3) {
        commands.push({ t: "Line", raw: [f32(), f32(), f32(), f32(), f32()], ctm: transform.slice(), color: color() });
      } else if (tag === 4) {
        var x = f32(), y = f32(), size = f32(), weight = u16();
        offset += 2; // italic and mono
        color();
        f32(); // max width
        offset += 1; // alignment
        if (bytes[offset++] !== 0) string(); // family
        commands.push({ t: "Text", str: string(), raw: [x, y], size: size, weight: weight, ctm: transform.slice() });
      } else if (tag === 5) {
        var svg = [f32(), f32(), f32(), f32()];
        var fill = null, stroke = null;
        if (bytes[offset++] !== 0) fill = color();
        if (bytes[offset++] !== 0) stroke = color();
        f32();
        commands.push({ t: "Svg", raw: svg, ctm: transform.slice(), fill: fill, stroke: stroke, path: string() });
      } else if (tag === 6) {
        var gradient = [f32(), f32(), f32(), f32()];
        for (var point = 0; point < 4; point++) f32();
        for (var radii = 0; radii < 4; radii++) f32();
        var stops = u16();
        for (var stop = 0; stop < stops; stop++) { f32(); color(); }
        commands.push({ t: "Grad", raw: gradient, ctm: transform.slice() });
      } else if (tag === 7) {
        offset += 16;
      } else if (tag === 8) {
      } else if (tag === 9) {
        stack.push(transform);
        transform = multiply(transform, [f32(), f32(), f32(), f32(), f32(), f32()]);
      } else if (tag === 10) {
        if (stack.length) transform = stack.pop();
      } else if (tag === 11) {
        var shadow = [f32(), f32(), f32(), f32(), f32(), f32(), f32(), f32()];
        commands.push({ t: "Shadow", raw: shadow, ctm: transform.slice(), color: color() });
      } else if (tag === 12) {
        for (var image = 0; image < 4; image++) f32();
        for (var imageValues = 0; imageValues < 8; imageValues++) f32();
        offset += 1;
        var idLength = u32();
        offset += idLength;
        u64();
        u32();
        u32();
        var pixelLength = u32();
        offset += pixelLength;
      } else if (tag === 13) {
        var hole = [f32(), f32(), f32(), f32()];
        for (var holeRadius = 0; holeRadius < 4; holeRadius++) f32();
        commands.push({ t: "Hole", raw: hole, ctm: transform.slice() });
      } else if (tag === 14) {
        var backdrop = [f32(), f32(), f32(), f32()];
        for (var backdropRadius = 0; backdropRadius < 4; backdropRadius++) f32();
        var blur = f32();
        commands.push({ t: "BackdropBlur", raw: backdrop, blur: blur, ctm: transform.slice() });
      } else {
        throw new Error("unknown command tag " + tag + " at " + (offset - 1));
      }
    }
    return commands;
  }

  function syncTextInput() {
    if (!wasm.demo_text_input) return;
    var active = wasm.demo_text_input() === 1;
    if (active !== lastTextActive) {
      lastTextActive = active;
      input.setAttribute("inputmode", active ? "text" : "none");
    }
    if (!active) return;
    input.style.left = wasm.demo_caret_x() + "px";
    input.style.top = wasm.demo_caret_y() + "px";
    input.style.height = Math.max(wasm.demo_caret_height(), 1) + "px";
  }

  function render() {
    if (!wasm || contextLost) return;
    var cssWidth = canvas.clientWidth;
    var cssHeight = canvas.clientHeight;
    if (!(cssWidth > 0) || !(cssHeight > 0)) return;
    window.__r10dbg = { disabled: disabledDemo, has: !!wasm.demo_set_disabled };
    if (wasm.demo_set_disabled) wasm.demo_set_disabled(disabledDemo ? 1 : 0);
    if (!wasm.demo_render(slugId, cssWidth, cssHeight, Math.min(window.devicePixelRatio || 1, 3))) return;
    window.__demoRenderCount = (window.__demoRenderCount || 0) + 1;
    window.__demoDrawCalls = demo_web_draw_calls();
    syncDamageStats();
    wantsFrame = wasm.demo_needs_frame() === 1;
    window.__demoWantsFrame = wantsFrame;
    if (window.__traceCommands) {
      var length = wasm.demo_command_len();
      var pointer = wasm.demo_command_ptr();
      var bytes = new Uint8Array(wasm.memory.buffer, pointer, length);
      window.__lastCommands = traceCommands(bytes, Math.min(window.devicePixelRatio || 1, 3));
    }
    syncTextInput();
  }

  function pump() {
    if (frameTimer !== null) {
      clearTimeout(frameTimer);
      frameTimer = null;
    }
    if (wantsFrame || drawRequested) {
      drawRequested = false;
      render();
      if (wantsFrame) drawRequested = true;
    }
    armFrameFallback();
  }

  function schedule() {
    requestAnimationFrame(schedule);
    pump();
  }

  function point(event) {
    var rect = canvas.getBoundingClientRect();
    return { x: event.clientX - rect.left, y: event.clientY - rect.top };
  }

  canvas.addEventListener("pointerdown", function (event) {
    event.preventDefault();
    focusDemo();
    var p = point(event);
    wasm.demo_pointer(1, p.x, p.y);
    render();
  });
  canvas.addEventListener("pointermove", function (event) {
    var p = point(event);
    wasm.demo_pointer(0, p.x, p.y);
    requestDraw();
  });
  canvas.addEventListener("pointerup", function (event) {
    var p = point(event);
    wasm.demo_pointer(2, p.x, p.y);
    render();
  });
  canvas.addEventListener("pointerleave", function () {
    wasm.demo_pointer(0, -1, -1);
    requestDraw();
  });
  canvas.addEventListener("contextmenu", function (event) {
    event.preventDefault();
    var p = point(event);
    wasm.demo_secondary(p.x, p.y);
    render();
  });
  canvas.addEventListener("wheel", function (event) {
    event.preventDefault();
    wasm.demo_wheel(event.deltaX, event.deltaY);
    render();
  }, { passive: false });

  function firstLine(file) {
    if (!file.size) return Promise.resolve("");
    if (file.type && file.type.indexOf("text/") !== 0 && file.type !== "application/json") {
      return Promise.resolve("");
    }
    return file.slice(0, 4096).text().then(function (text) {
      var line = text.split("\n")[0].replace(/^\s+|\s+$/g, "");
      line = line.replace(/[\u0000-\u0008\u000b-\u001f\u007f]/g, "");
      return line.slice(0, 80);
    }).catch(function () { return ""; });
  }

  function hostDrop(files) {
    Promise.all(files.slice(0, 8).map(function (file) {
      return firstLine(file).then(function (line) {
        return file.name.replace(/[\t\r\n]/g, " ") + "\t" + file.size + "\t" + line;
      });
    })).then(function (rows) {
      var bytes = new TextEncoder().encode(rows.join("\n"));
      if (!wasm.demo_host_buffer || bytes.length > 65536) return;
      var pointer = wasm.demo_host_buffer();
      new Uint8Array(wasm.memory.buffer, pointer, bytes.length).set(bytes);
      wasm.demo_drop_files(bytes.length);
      render();
    });
  }

  canvas.addEventListener("dragover", function (event) {
    event.preventDefault();
    if (event.dataTransfer) event.dataTransfer.dropEffect = "copy";
    if (wasm.demo_drag_hover) wasm.demo_drag_hover(1);
    requestDraw();
  });
  canvas.addEventListener("dragleave", function () {
    if (wasm.demo_drag_hover) wasm.demo_drag_hover(0);
    requestDraw();
  });
  canvas.addEventListener("drop", function (event) {
    event.preventDefault();
    if (wasm.demo_drag_hover) wasm.demo_drag_hover(0);
    var files = event.dataTransfer ? Array.prototype.slice.call(event.dataTransfer.files || []) : [];
    if (files.length) hostDrop(files);
  });

  var keys = {
    Tab: 1, Enter: 2, " ": 3, ArrowLeft: 4, ArrowRight: 5, ArrowUp: 6,
    ArrowDown: 7, Escape: 8, Backspace: 9, Delete: 10, Home: 11, End: 12,
    PageUp: 13, PageDown: 14
  };
  function textFieldFocused() {
    return !!(wasm && wasm.demo_text_input && wasm.demo_text_input() === 1);
  }
  function sendText(text) {
    for (var index = 0; index < text.length; index++) {
      var code = text.codePointAt(index);
      if (code > 0xffff) index++;
      wasm.demo_text(code);
    }
    render();
  }

  var composing = false;
  input.addEventListener("keydown", function (event) {
    if (event.isComposing || event.keyCode === 229) return;
    if ((event.ctrlKey || event.metaKey) && textFieldFocused()) {
      var command = event.key.toLowerCase();
      if (command === "c" || command === "x") {
        event.preventDefault();
        wasm.demo_key(command === "c" ? 15 : 16);
        writeNavigatorClipboard();
        render();
        return;
      }
      if (command === "v") {
        event.preventDefault();
        if (navigator.clipboard && navigator.clipboard.readText) {
          navigator.clipboard.readText().then(function (text) {
            setHostClipboard(text || "");
            wasm.demo_key(17);
            render();
          }).catch(function () {
            wasm.demo_key(17);
            render();
          });
        } else {
          wasm.demo_key(17);
          render();
        }
        return;
      }
    }
    var code = keys[event.key];
    if (code !== undefined) {
      if (event.key === " " && textFieldFocused()) return;
      event.preventDefault();
      wasm.demo_key(code);
      render();
      return;
    }
    if (event.ctrlKey || event.metaKey || event.altKey) return;
  });

  input.addEventListener("beforeinput", function (event) {
    if (event.isComposing || composing) return;
    if (event.inputType === "insertText" || event.inputType === "insertFromPaste") {
      if (event.data) {
        event.preventDefault();
        sendText(event.data);
      }
    }
  });

  input.addEventListener("paste", function (event) {
    if (!textFieldFocused()) return;
    event.preventDefault();
    var text = event.clipboardData ? event.clipboardData.getData("text") : "";
    setHostClipboard(text || "");
    wasm.demo_key(17);
    render();
  });

  var encoder = new TextEncoder();
  function sendComposition(kind, value, cursorUtf16) {
    if (!wasm || !wasm.memory) return;
    var bytes = encoder.encode(value || "");
    var pointer = wasm.demo_host_buffer();
    new Uint8Array(wasm.memory.buffer, pointer, bytes.length).set(bytes);
    var cursor = encoder.encode((value || "").slice(0, Math.max(0, cursorUtf16 || 0))).length;
    wasm.demo_composition(kind, bytes.length, cursor);
  }
  function setHostClipboard(text) {
    if (!wasm || !wasm.memory) return;
    var bytes = encoder.encode(text || "");
    var pointer = wasm.demo_host_buffer();
    new Uint8Array(wasm.memory.buffer, pointer, bytes.length).set(bytes);
    wasm.demo_clipboard_set(bytes.length);
  }
  function hostClipboardText() {
    if (!wasm || !wasm.memory) return "";
    var length = wasm.demo_clipboard_text();
    var pointer = wasm.demo_host_buffer();
    return encoder.decode(new Uint8Array(wasm.memory.buffer, pointer, length));
  }
  function writeNavigatorClipboard() {
    if (!navigator.clipboard || !navigator.clipboard.writeText) return;
    navigator.clipboard.writeText(hostClipboardText()).catch(function () {});
  }

  input.addEventListener("compositionstart", function () {
    composing = true;
    sendComposition(0, input.value, input.selectionStart);
    render();
  });
  input.addEventListener("compositionupdate", function () {
    sendComposition(1, input.value, input.selectionStart);
    render();
  });
  input.addEventListener("compositionend", function (event) {
    composing = false;
    if (event.data) sendComposition(2, event.data, event.data.length);
    else sendComposition(3, "", 0);
    input.value = "";
    render();
  });

  if (window.ResizeObserver) new ResizeObserver(resize).observe(canvas);
  window.addEventListener("resize", resize);

  canvas.addEventListener("webglcontextlost", function (event) {
    event.preventDefault();
    contextLost = true;
    window.__demoGl = false;
  });
  canvas.addEventListener("webglcontextrestored", function () {
    contextLost = false;
    attach(forcedCpu);
    requestDraw();
  });

  init("./demo.wasm?v=a648de8176").then(function () {
    wasm = __myrust_raw_exports();
    window.__demoCanvas = canvas;
    window.__demoCommands = function () { return window.__lastCommands || []; };
  window.__demoPixel = function (x, y) { return wasm.demo_web_debug_pixel(x, y); };
  window.__demoInstances = function () {
    if (!wasm || !wasm.demo_web_debug_instances_len) return [];
    var length = wasm.demo_web_debug_instances_len();
    var pointer = wasm.demo_web_debug_instances_ptr();
    if (!length || !pointer) return [];
    return Array.from(new Float32Array(wasm.memory.buffer, pointer, length));
  };
    window.__demoSelected = function () { return wasm.demo_selected(); };
    window.__demoTick = function () { return wasm.demo_tick(); };
    window.__demoProbe = function () { return wasm.demo_probe(); };
    window.__demoTextSelection = function () {
      return {
        start: wasm.demo_text_selection_start(),
        end: wasm.demo_text_selection_end(),
        caret: wasm.demo_caret_x(),
        caretY: wasm.demo_caret_y(),
        caretHeight: wasm.demo_caret_height(),
        bounds: [0, 1, 2, 3].map(i => wasm.demo_text_bounds(i)),
      };
    };
    window.__demoRender = render;
    attach(forcedCpu);
    canvas.setAttribute("data-ready", "true");
    render();
    requestAnimationFrame(schedule);
  }).catch(function (error) {
    window.__demoError = String((error && error.stack) || error);
    console.error("MyRust demo failed:", error);
    var fallback = canvas.getContext("2d");
    if (!fallback) return;
    fallback.fillStyle = "#111827";
    fallback.fillRect(0, 0, canvas.width, canvas.height);
    fallback.fillStyle = "#fca5a5";
    fallback.font = "14px monospace";
    fallback.fillText("demo failed: " + error.message, 16, 32);
  });
})();
