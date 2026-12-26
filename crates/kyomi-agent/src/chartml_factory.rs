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

/// Create a configured ChartML instance and register the document-scoped
/// `style` and `config` components in source order without a palette
/// override. Used by the unit tests; production render paths use the same
/// setup through `create_chartml_with_options`.
#[cfg(test)]
fn create_chartml_with_theme_and_components(
    theme: Theme,
    components: &[String],
) -> Result<ChartML, String> {
    create_chartml_with_options(theme, components, None)
}

fn create_chartml_with_options(
    theme: Theme,
    components: &[String],
    default_palette: Option<&[String]>,
) -> Result<ChartML, String> {
    let mut chartml = create_chartml_with_theme(theme);
    if let Some(colors) = default_palette {
        // Set the palette as the ChartML fallback, matching the browser
        // factory. Authored chart/style/config colors must win over it.
        chartml.set_default_palette(colors.to_vec());
    }
    kyomi_chartml_document::register_chartml_components(&mut chartml, components)?;
    Ok(chartml)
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
/// * `palette` — optional default color palette set on the ChartML instance
/// * `components` — document-scoped `style` and `config` components to
///   register on the render instance
pub async fn render_chart_to_png(
    yaml: &str,
    width: u32,
    height: u32,
    density: u32,
    palette: Option<&[String]>,
    components: &[String],
) -> Result<Vec<u8>, String> {
    render_async(
        yaml,
        width,
        height,
        density,
        palette,
        RenderJob {
            theme: kyomi_theme(false),
            background: [255, 255, 255],
            components,
        },
    )
    .await
}

/// Surface selection and canvas background for a PNG render.
#[derive(Clone, Copy, Debug)]
pub struct RenderSurface {
    pub dark: bool,
    pub background: [u8; 3],
}

/// Internal render job arguments kept in one struct so the shared render path
/// stays below the argument-count limit without suppressing lints.
struct RenderJob<'a> {
    theme: Theme,
    background: [u8; 3],
    components: &'a [String],
}

/// Render a ChartML spec to PNG for placement on a specific surface color.
///
/// Like [`render_chart_to_png`], but selects the light or dark Kyomi chart
/// chrome and fills the canvas with `surface.background` instead of white. The
/// theme's `bg` (used for separator strokes — dot halos, pie slice gaps,
/// stacked bar segment borders) is overridden to the same color so those
/// strokes visually disappear into the canvas.
///
/// Used by the email path to render a dark-mode chart variant that blends
/// into the email's dark content card.
pub async fn render_chart_to_png_on_surface(
    yaml: &str,
    width: u32,
    height: u32,
    density: u32,
    palette: Option<&[String]>,
    surface: RenderSurface,
    components: &[String],
) -> Result<Vec<u8>, String> {
    let mut theme = kyomi_theme(surface.dark);
    theme.bg = format!(
        "#{:02X}{:02X}{:02X}",
        surface.background[0], surface.background[1], surface.background[2]
    );
    render_async(
        yaml,
        width,
        height,
        density,
        palette,
        RenderJob {
            theme,
            background: surface.background,
            components,
        },
    )
    .await
}

/// Shared async render pipeline: palette injection, font registration, and
/// spawn-blocking rasterization with an explicit theme + canvas background.
async fn render_async(
    yaml: &str,
    width: u32,
    height: u32,
    density: u32,
    palette: Option<&[String]>,
    job: RenderJob<'_>,
) -> Result<Vec<u8>, String> {
    ensure_fonts_registered();

    let final_yaml = yaml.to_string();
    let default_palette = palette.map(<[String]>::to_vec);
    let components = job.components.to_vec();
    let theme = job.theme;
    let background = job.background;

    // Rasterization (SVG parse → tiny-skia → PNG encode) is CPU-bound and
    // synchronous — offload it to the blocking thread pool.
    tokio::task::spawn_blocking(move || {
        let chartml = create_chartml_with_options(
            theme,
            &components,
            default_palette.as_deref(),
        )?;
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
    components: &[String],
) -> Result<Vec<u8>, String> {
    ensure_fonts_registered();
    let chartml =
        create_chartml_with_options(kyomi_theme(false), components, palette)?;

    chartml_render::render_to_png(&chartml, yaml, width, height, density)
        .map_err(|e| format!("Chart rendering failed: {e}"))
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

    #[test]
    fn document_components_apply_named_style_and_config_to_chart_resolution() {
        let components = vec![
            "type: style\nversion: 1\nname: compact\nheight: 275\ncolors: [\"#112233\", \"#445566\"]\n"
                .to_string(),
            "type: config\nversion: 1\nstyle: compact\n".to_string(),
        ];
        let chartml =
            create_chartml_with_theme_and_components(kyomi_theme(false), &components)
                .expect("document components register");
        let chart = concat!(
            "type: chart\nversion: 1\ntitle: Revenue\n",
            "data:\n  provider: inline\n  rows: []\nvisualize:\n  type: bar\n",
        );
        let spec = chartml
            .resolve_chart_from_yaml(chart, None)
            .expect("chart resolves with document components");
        let style = spec.visualize.style.expect("resolved style");
        assert_eq!(style.height, Some(275.0));
        assert_eq!(
            style.colors,
            Some(vec!["#112233".to_string(), "#445566".to_string()])
        );
    }

    #[test]
    fn render_png_applies_document_component_height() {
        fn png_height(bytes: &[u8]) -> u32 {
            u32::from_be_bytes(bytes[20..24].try_into().expect("PNG IHDR height"))
        }

        let components = vec![
            "type: style\nversion: 1\nname: compact\nheight: 275\n".to_string(),
            "type: config\nversion: 1\nstyle: compact\n".to_string(),
        ];
        let chart = concat!(
            "type: chart\nversion: 1\ntitle: Revenue\n",
            "data:\n  provider: inline\n  rows:\n",
            "    - { month: Jan, revenue: 10 }\n",
            "    - { month: Feb, revenue: 20 }\n",
            "visualize:\n  type: bar\n  columns: month\n  rows: revenue\n",
        );
        let with_components =
            render_chart_to_png_sync(chart, 600, 400, 72, None, &components)
                .expect("configured chart renders");
        let without_components = render_chart_to_png_sync(chart, 600, 400, 72, None, &[])
            .expect("default chart renders");
        assert!(
            png_height(&with_components) < png_height(&without_components),
            "document-scoped config height must reach the PNG output"
        );
    }

    #[test]
    fn document_style_colors_beat_the_default_palette() {
        let components = vec![
            "type: style\nversion: 1\nname: branded\ncolors: [\"#112233\", \"#445566\"]\n"
                .to_string(),
            "type: config\nversion: 1\nstyle: branded\n".to_string(),
        ];
        let chart = concat!(
            "type: chart\nversion: 1\ntitle: Revenue\n",
            "data:\n  provider: inline\n  rows:\n",
            "    - { month: Jan, revenue: 10 }\n",
            "    - { month: Feb, revenue: 20 }\n",
            "visualize:\n  type: bar\n  columns: month\n  rows: revenue\n",
        );
        let palette = vec!["#FF0000".to_string(); 12];
        let configured = create_chartml_with_options(
            kyomi_theme(false),
            &components,
            Some(&palette),
        )
        .expect("configured factory");
        let spec = configured
            .resolve_chart_from_yaml(chart, None)
            .expect("style resolves");
        assert_eq!(
            spec.visualize.style.and_then(|style| style.colors),
            Some(vec!["#112233".to_string(), "#445566".to_string()])
        );

        let with_palette =
            render_chart_to_png_sync(chart, 600, 400, 72, Some(&palette), &components)
                .expect("chart with default palette renders");
        let without_palette =
            render_chart_to_png_sync(chart, 600, 400, 72, None, &components)
                .expect("chart without default palette renders");
        assert_eq!(
            with_palette, without_palette,
            "document colors must override the default palette on the render path"
        );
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

        let error = render_chart_to_png(&chart(&[&copy]), 400, 300, 72, None, &[])
            .await
            .expect_err("COPY is not accepted");
        assert!(error.contains("The SQL step accepts queries"), "{error}");
        assert!(!out.exists());

        let setup = [
            "CREATE VIEW v AS SELECT a, b FROM source",
            "SELECT a, b FROM v",
        ];
        render_chart_to_png(&chart(&setup), 400, 300, 72, None, &[])
            .await
            .expect("a query over an in-memory view still draws");
        std::fs::remove_dir_all(&dir).expect("remove scratch directory");
    }
}
