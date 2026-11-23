//! Native UI with an embedded WebView region.
//!
//! The red container shows where the region would be without a hole. The
//! hole erases the destination coverage; the system WebView is the child
//! view above it, so the screenshot must show the page, not the red box.

use anyhow::Result;
use myrust_core::app::{App, WindowConfig, WindowContent};
use myrust_core::ui::{Color, DrawCommand, NativeUi, Radius, column, container, text};

const PAGE: &str = r#"<!doctype html>
<html>
<head><meta charset="utf-8"><title>Embedded page</title>
<style>
  html, body { margin: 0; height: 100%; }
  body {
    background: rgb(0, 160, 80);
    color: white;
    font: 600 44px/1.2 system-ui, sans-serif;
    display: grid;
    place-items: center;
  }
</style></head>
<body>WEBVIEW HOLE</body>
</html>"#;

fn main() -> Result<()> {
    let mut app = App::new("myrust-webview-hole")?;
    let native = NativeUi::new(|context| {
        column(context)
            .fill()
            .background(Color::rgb(24, 24, 27), 0.0)
            .gap(24.0)
            .padding(32.0)
            .children(|context| {
                text(context, "Metal hole: the green box is the WebView")
                    .font_size(22.0)
                    .color(Color::rgb(238, 238, 242));
                container(context)
                    .size(640.0, 300.0)
                    .background(Color::rgb(220, 40, 40), 0.0)
                    .draw([DrawCommand::Hole {
                        x: 0.0,
                        y: 0.0,
                        width: 640.0,
                        height: 300.0,
                        radius: Radius::all(0.0),
                    }])
                    .children(|context| {
                        context
                            .web_view("embedded", 640.0, 300.0)
                            .html(PAGE);
                    });
                text(context, "Everything outside the hole is native UI.")
                    .font_size(16.0)
                    .color(Color::rgb(160, 160, 168));
            });
    });

    app.on_ready(move |context| {
        context.create_window(WindowConfig {
            title: "MyRust WebView Hole".to_string(),
            width: 760.0,
            height: 520.0,
            content: Some(WindowContent::NativeUi(native.clone())),
            ..WindowConfig::default()
        })?;
        Ok(())
    });

    app.run()
}
