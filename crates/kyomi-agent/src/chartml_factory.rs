// SPDX-License-Identifier: AGPL-3.0-or-later

//! Factory for creating configured ChartML instances with all renderers
//! and the DataFusion transform middleware registered.

use async_trait::async_trait;
use chartml_core::resolver::{DataSourceProvider, FetchError, FetchRequest, FetchResult};
use chartml_core::theme::Theme;
use kyomi_chart_theme::kyomi_theme;
use chartml_core::ChartML;
use chartml_datafusion::DataFusionTransform;
use std::sync::Once;

use crate::pdf_typst::bundled_fonts_owned;

/// Ensures chartml-render's shared font database is seeded with the
/// compile-time embedded Kyomi fonts (Instrument Serif, DM Sans, Geist
/// Mono) exactly once per process. Called at the top of every public
/// render entry point below — the first invocation wins, subsequent
/// invocations short-circuit via `Once::call_once`.
///
/// Without this, resvg's rasterizer can't resolve the `'DM Sans'` /
/// `'Instrument Serif'` / `'Geist Mono'` family names that the Kyomi
/// chart theme sets in SVG `font-family` attributes, and silently drops
/// every text element in the chart (tick labels, axis labels, titles,
/// legends). The PNG comes out with bars and gridlines but no text.
fn ensure_fonts_registered() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        // `init_font_database` returns `false` if the fontdb has already
        // been lazily initialized by a prior render in this process. That
        // case is only possible if some other code path triggered rendering
        // before kyomi-agent's first call reaches here, which shouldn't
        // happen in the normal process lifecycle but we don't error on it —
        // the render proceeds with system-only fonts, which is strictly
        // better than panicking.
        let _ = chartml_render::init_font_database(bundled_fonts_owned());
    });
}

/// Create a fully configured ChartML instance with all chart renderers,
/// the DataFusion transform pipeline, and the Kyomi editorial theme
/// applied. Every server-side chart render path (PDF export, email
/// snapshots, watches alerts) should use this factory so
/// chart chrome matches the dashboard viewer's browser rendering.
///
/// PDF snapshots are always rendered in light mode — print media has no
/// dark-mode preference. Email renders BOTH variants (the recipient's
/// preference is unknowable at render time) and the template's
/// `prefers-color-scheme` CSS swaps them client-side — see
/// [`render_chart_to_png_on_surface`] and `alert::build_chart_img_html`.
pub fn create_chartml() -> ChartML {
    create_chartml_with_theme(kyomi_theme(false))
}

/// Create a configured ChartML instance with an explicit theme. Exposed
/// so callers that need non-default chrome (e.g. a future dark-mode
/// scheduled report) can supply their own `Theme` without duplicating
/// the renderer registration boilerplate.
pub fn create_chartml_with_theme(theme: Theme) -> ChartML {
    let mut chartml = ChartML::new();

    // Register all chart type renderers (shared with the browser apps)
    kyomi_chart_theme::register_kyomi_renderers(&mut chartml);

    // The server draws from datasource query results and inline rows only.
    // This replaces ChartML's built-in `data: { url }` provider.
    chartml.register_provider("http", WebAddressRefused);

    // Register DataFusion-based transform middleware (sql, aggregate, forecast)
    chartml.register_transform(DataFusionTransform);

    // Editorial chart chrome — Variant A typography, shape, and colors.
    chartml.set_theme(theme);

    chartml
}

/// Stands in for ChartML's web data provider on the server.
struct WebAddressRefused;

#[async_trait]
impl DataSourceProvider for WebAddressRefused {
    async fn fetch(&self, _request: FetchRequest) -> Result<FetchResult, FetchError> {
        Err(FetchError::Other(
            "Charts drawn on the server cannot load data from a web address. \
             Use a datasource query or inline rows."
                .to_string(),
        ))
    }
}

/// Render a ChartML spec (with inline data) to PNG bytes.
///
/// This is the primary entry point for server-side chart rendering.
/// The caller is responsible for resolving datasource queries to inline data
/// before calling this function.
///
/// The SVG rasterization step (resvg + tiny-skia) is CPU-intensive and
/// synchronous — it runs on the blocking thread pool via `spawn_blocking` so
/// it does not starve the Tokio async runtime.
///
/// # Arguments
/// * `yaml` — ChartML YAML spec string (with inline data already resolved)
/// * `width` — chart width in CSS pixels
/// * `height` — chart height in CSS pixels
/// * `density` — DPI (72 = 1x, 144 = 2x for PDF)
/// * `palette` — optional color palette to inject into the spec
pub async fn render_chart_to_png(
    yaml: &str,
    width: u32,
    height: u32,
    density: u32,
    palette: Option<&[String]>,
) -> Result<Vec<u8>, String> {
    render_async(
        yaml,
        width,
        height,
        density,
        palette,
        kyomi_theme(false),
        [255, 255, 255],
    )
    .await
}

/// Render a ChartML spec to PNG for placement on a specific surface color.
///
/// Like [`render_chart_to_png`], but selects the light or dark Kyomi chart
/// chrome and fills the canvas with `surface` instead of white. The theme's
/// `bg` (used for separator strokes — dot halos, pie slice gaps, stacked bar
/// segment borders) is overridden to the same color so those strokes
/// visually disappear into the canvas.
///
/// Used by the email path to render a dark-mode chart variant that blends
/// into the email's dark content card.
pub async fn render_chart_to_png_on_surface(
    yaml: &str,
    width: u32,
    height: u32,
    density: u32,
    palette: Option<&[String]>,
    dark: bool,
    surface: [u8; 3],
) -> Result<Vec<u8>, String> {
    let mut theme = kyomi_theme(dark);
    theme.bg = format!("#{:02X}{:02X}{:02X}", surface[0], surface[1], surface[2]);
    render_async(yaml, width, height, density, palette, theme, surface).await
}

/// Shared async render pipeline: palette injection, font registration, and
/// spawn-blocking rasterization with an explicit theme + canvas background.
async fn render_async(
    yaml: &str,
    width: u32,
    height: u32,
    density: u32,
    palette: Option<&[String]>,
    theme: Theme,
    background: [u8; 3],
) -> Result<Vec<u8>, String> {
    ensure_fonts_registered();

    // If a palette is provided, inject it into the spec's style.colors.
    // Do this before entering spawn_blocking so we work with owned data.
    let final_yaml = if let Some(colors) = palette {
        inject_palette(yaml, colors)
    } else {
        yaml.to_string()
    };

    // Rasterization (SVG parse → tiny-skia → PNG encode) is CPU-bound and
    // synchronous — offload it to the blocking thread pool.
    tokio::task::spawn_blocking(move || {
        let chartml = create_chartml_with_theme(theme);
        chartml_render::render_to_png_with_background(
            &chartml, &final_yaml, width, height, density, background,
        )
        .map_err(|e| format!("Chart rendering failed: {e}"))
    })
    .await
    .map_err(|e| format!("Chart rendering panicked: {e}"))?
}

/// Render a ChartML spec synchronously (for specs without async transforms).
pub fn render_chart_to_png_sync(
    yaml: &str,
    width: u32,
    height: u32,
    density: u32,
    palette: Option<&[String]>,
) -> Result<Vec<u8>, String> {
    ensure_fonts_registered();
    let chartml = create_chartml();

    let final_yaml = if let Some(colors) = palette {
        inject_palette(yaml, colors)
    } else {
        yaml.to_string()
    };

    chartml_render::render_to_png(&chartml, &final_yaml, width, height, density)
        .map_err(|e| format!("Chart rendering failed: {e}"))
}

/// Inject a color palette into a ChartML YAML spec.
///
/// Adds `style.colors` to the visualize section of the spec.
/// If the spec already has colors, the palette is not injected.
fn inject_palette(yaml: &str, palette: &[String]) -> String {
    // Parse as JSON Value so we can manipulate the structure
    let mut value: serde_json::Value = match serde_yaml::from_str(yaml) {
        Ok(v) => v,
        Err(_) => return yaml.to_string(),
    };

    // Handle both single chart and array-of-documents formats
    let inject_into = |chart: &mut serde_json::Value, colors: &[String]| {
        if let Some(vis) = chart.get_mut("visualize") {
            let style = vis.as_object_mut()
                .and_then(|v| {
                    v.entry("style")
                        .or_insert_with(|| serde_json::json!({}));
                    v.get_mut("style")
                });
            if let Some(style) = style
                && style.get("colors").is_none()
                && let Some(s) = style.as_object_mut()
            {
                s.insert("colors".to_string(), serde_json::json!(colors));
            }
        }
    };

    match &mut value {
        serde_json::Value::Array(items) => {
            for item in items.iter_mut() {
                if item.get("type").and_then(|t| t.as_str()) == Some("chart") {
                    inject_into(item, palette);
                }
            }
        }
        obj if obj.get("type").and_then(|t| t.as_str()) == Some("chart") => {
            inject_into(obj, palette);
        }
        _ => {}
    }

    serde_yaml::to_string(&value).unwrap_or_else(|_| yaml.to_string())
}


#[cfg(test)]
#[path = "chartml_html_tests.rs"]
mod html_safety_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// The server-side render paths draw exactly the chart types the browser
    /// apps do, because every one of them registers through
    /// `register_kyomi_renderers`. Before KYO-1001 this list lacked `donut`, so
    /// a donut chart rendered in the browser but not in a PDF or email.
    #[test]
    fn create_chartml_registers_every_kyomi_chart_type() {
        let mut registered = create_chartml().registry().renderer_types();
        registered.sort();

        assert_eq!(registered, kyomi_chart_theme::KYOMI_CHART_TYPES);
    }

    #[tokio::test]
    async fn chart_sql_accepts_only_queries_and_in_memory_setup() {
        let dir = std::env::temp_dir().join(format!("kyomi-chart-sql-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create scratch directory");
        let out = dir.join("out.csv");
        let chart = |sql: &[&str]| {
            serde_json::json!({
                "type": "chart",
                "version": 1,
                "data": { "rows": [{ "a": "x", "b": 1 }] },
                "transform": { "sql": sql },
                "visualize": { "type": "bar", "columns": "a", "rows": "b" },
            })
            .to_string()
        };
        let copy = format!("COPY (SELECT 1 AS a) TO '{}' STORED AS CSV", out.display());

        let error = render_chart_to_png(&chart(&[&copy]), 400, 300, 72, None)
            .await
            .expect_err("COPY is not accepted");
        assert!(error.contains("The SQL step accepts queries"), "{error}");
        assert!(!out.exists());

        let setup = [
            "CREATE VIEW v AS SELECT a, b FROM source",
            "SELECT a, b FROM v",
        ];
        render_chart_to_png(&chart(&setup), 400, 300, 72, None)
            .await
            .expect("a query over an in-memory view still draws");
        std::fs::remove_dir_all(&dir).expect("remove scratch directory");
    }
}
