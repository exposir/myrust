#!/usr/bin/env python3
"""Patch wasm-bindgen's web glue for the docs demo.

The demo predates wasm-bindgen and its layout code calls a few small browser
measurement imports. wasm-bindgen cannot see those raw `env` imports, so it
emits one bare `env` namespace per import. This script supplies those imports
from Canvas 2D, fixes the generated wasm path, and exposes the untouched raw
C-ABI exports used by the host and the functional suite.
"""
from __future__ import annotations

import pathlib
import sys

path = pathlib.Path(sys.argv[1])
text = path.read_text()

lines = [
    line
    for line in text.splitlines(keepends=True)
    if not (line.startswith("import * as import") and 'from "env"' in line)
]
text = "".join(lines)

measure_imports = r'''
// Canvas 2D measurements for the UI's shared text layout. The renderer and
// glyphs are still owned by Rust; this only supplies browser font metrics.
const __demoMeasureCanvas = document.createElement("canvas");
const __demoMeasureCtx = __demoMeasureCanvas.getContext("2d");
const __demoMeasureDecoder = new TextDecoder();
function __demoCssFamily(name) {
    if (!name) {
        return 'system-ui, -apple-system, "Segoe UI", Roboto, "Helvetica Neue", Arial, "Noto Sans", sans-serif';
    }
    const lower = String(name).toLowerCase();
    if (lower === "system-ui") {
        return 'system-ui, -apple-system, "Segoe UI", Roboto, "Helvetica Neue", Arial, "Noto Sans", sans-serif, "Apple Color Emoji", "Segoe UI Emoji"';
    }
    if (lower === "sans-serif") return "sans-serif";
    if (lower === "serif") return "serif";
    if (lower === "monospace") {
        return 'ui-monospace, SFMono-Regular, Menlo, Consolas, "Liberation Mono", monospace';
    }
    return '"' + String(name).replace(/"/g, '\\"') + '"';
}
function __demoMeasure(ptr, len, css) {
    const text = __demoMeasureDecoder.decode(new Uint8Array(wasm.memory.buffer, ptr, len));
    __demoMeasureCtx.font = css;
    return __demoMeasureCtx.measureText(text).width;
}
const import1 = {
    myrust_now_ms() { return performance.now(); },
    myrust_measure_text(ptr, len, size) {
        return __demoMeasure(ptr, len, `${size > 0 ? size : 14}px system-ui, -apple-system, "Segoe UI", Roboto, "Helvetica Neue", Arial, "Noto Sans", sans-serif`);
    },
    myrust_text_ascent(size, flags) {
        const style = (flags & 1 ? "italic " : "") + (flags & 4 ? "bold " : "");
        const family = flags & 2
            ? 'ui-monospace, SFMono-Regular, Menlo, Consolas, "Liberation Mono", monospace'
            : 'system-ui, -apple-system, "Segoe UI", Roboto, "Helvetica Neue", Arial, "Noto Sans", sans-serif';
        __demoMeasureCtx.font = style + (size > 0 ? size : 14) + "px " + family;
        const metrics = __demoMeasureCtx.measureText("Hg");
        const ascent = metrics.fontBoundingBoxAscent;
        return ascent > 0 ? ascent : (size > 0 ? size : 14) * 0.93;
    },
    myrust_text_descent(size, flags) {
        const style = (flags & 1 ? "italic " : "") + (flags & 4 ? "bold " : "");
        const family = flags & 2
            ? 'ui-monospace, SFMono-Regular, Menlo, Consolas, "Liberation Mono", monospace'
            : 'system-ui, -apple-system, "Segoe UI", Roboto, "Helvetica Neue", Arial, "Noto Sans", sans-serif';
        __demoMeasureCtx.font = style + (size > 0 ? size : 14) + "px " + family;
        const descent = __demoMeasureCtx.measureText("Hg").fontBoundingBoxDescent;
        return descent > 0 ? descent : (size > 0 ? size : 14) * 0.25;
    },
    myrust_text_x_height(size, flags) {
        const style = (flags & 1 ? "italic " : "") + (flags & 4 ? "bold " : "");
        const family = flags & 2
            ? 'ui-monospace, SFMono-Regular, Menlo, Consolas, "Liberation Mono", monospace'
            : 'system-ui, -apple-system, "Segoe UI", Roboto, "Helvetica Neue", Arial, "Noto Sans", sans-serif';
        __demoMeasureCtx.font = style + (size > 0 ? size : 14) + "px " + family;
        return __demoMeasureCtx.measureText("x").actualBoundingBoxAscent;
    },
    myrust_measure_text_family(ptr, len, size, italic, mono, weight, familyPtr, familyLen) {
        const family = familyLen
            ? __demoMeasureDecoder.decode(new Uint8Array(wasm.memory.buffer, familyPtr, familyLen))
            : null;
        const style = (italic ? "italic " : "") + (weight > 0 ? weight : 400) + " ";
        return __demoMeasure(ptr, len, style + (size > 0 ? size : 14) + "px " + __demoCssFamily(family));
    },
    myrust_measure_text_weighted(ptr, len, size, italic, mono, weight) {
        const style = (italic ? "italic " : "") + (weight > 0 ? weight : 400) + " ";
        const family = mono
            ? 'ui-monospace, SFMono-Regular, Menlo, Consolas, "Liberation Mono", monospace'
            : 'system-ui, -apple-system, "Segoe UI", Roboto, "Helvetica Neue", Arial, "Noto Sans", sans-serif';
        return __demoMeasure(ptr, len, style + (size > 0 ? size : 14) + "px " + family);
    },
    myrust_measure_text_styled(ptr, len, size, flags) {
        const style = (flags & 1 ? "italic " : "") + (flags & 4 ? "bold " : "");
        const family = flags & 2
            ? 'ui-monospace, SFMono-Regular, Menlo, Consolas, "Liberation Mono", monospace'
            : 'system-ui, -apple-system, "Segoe UI", Roboto, "Helvetica Neue", Arial, "Noto Sans", sans-serif';
        return __demoMeasure(ptr, len, style + (size > 0 ? size : 14) + "px " + family);
    },
};
const import2 = import1;
const import3 = import1;
const import4 = import1;
const import5 = import1;
const import6 = import1;
const import7 = import1;
'''

needle = "let WASM_VECTOR_LEN = 0;"
if needle not in text:
    raise SystemExit("patch_demo_glue: WASM_VECTOR_LEN marker missing")
text = text.replace(needle, needle + measure_imports, 1)
text = text.replace("new URL('demo_glue_bg.wasm', import.meta.url)", "new URL('demo.wasm', import.meta.url)")
text += "\n// Raw C-ABI exports used by the page's event bridge and trace parser.\nexport function __myrust_raw_exports() { return wasm; }\n"
path.write_text(text)
