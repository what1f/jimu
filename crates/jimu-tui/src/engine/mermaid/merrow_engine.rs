//! Pure-Rust Mermaid PNG rendering engine backed by `merrow`.

use super::{
    MAX_OUTPUT_MEGAPIXELS, MermaidEngine, MermaidError, MermaidTheme, RenderParams,
    RenderedDiagram, Rgba,
};

/// Pure-Rust Mermaid PNG renderer powered by `merrow` (zero external `mmdc`/Node/Chromium).
#[derive(Debug, Default, Clone, Copy)]
pub struct MerrowEngine;

impl MerrowEngine {
    /// Construct a new pure-Rust `merrow` engine.
    pub fn new() -> Self {
        Self
    }

    /// Render a diagram once at its natural readable size (capped at the 255-cell Kitty limit).
    ///
    /// Width changes are handled by terminal placement scaling (`a=p`) rather than re-rasterizing.
    pub fn render_natural(
        &self,
        source: &str,
        theme: MermaidTheme,
        background: Option<Rgba>,
    ) -> Result<RenderedDiagram, MermaidError> {
        let mut merrow_theme = merrow_theme_for(theme);
        if let Some(bg) = background {
            merrow_theme = merrow_theme.with_background(bg.to_hex());
        }
        let options = merrow::RenderOptions::png().with_theme(merrow_theme);
        render_with_options(source, &options, 0)
    }
}

impl MermaidEngine for MerrowEngine {
    fn render(&self, source: &str, params: &RenderParams) -> Result<RenderedDiagram, MermaidError> {
        let mut theme = merrow_theme_for(params.theme);
        if let Some(bg) = params.background {
            theme = theme.with_background(bg.to_hex());
        }
        let mut options = merrow::RenderOptions::png().with_theme(theme);
        if params.target_width_px > 0 {
            // Convert target HiDPI pixel width (~16 px/cell) to terminal column budget.
            let target_px = params.target_width_px.max(params.min_width_px);
            let cols = ((target_px as f32) / 16.0)
                .round()
                .clamp(20.0, f32::from(u16::MAX)) as usize;
            options.max_width = Some(cols);
        } else if params.scale > 0.0 {
            options.png_scale = Some(params.scale);
        }
        render_with_options(source, &options, params.max_height_px)
    }
}

fn merrow_theme_for(theme: MermaidTheme) -> merrow::Theme {
    match theme {
        MermaidTheme::Light => merrow::Theme::light(),
        MermaidTheme::Dark => merrow::Theme::dark(),
    }
}

fn render_with_options(
    source: &str,
    options: &merrow::RenderOptions,
    max_height_px: u32,
) -> Result<RenderedDiagram, MermaidError> {
    let output = merrow::render(source, options).map_err(map_merrow_error)?;
    let merrow::RenderOutput::Png(png) = output else {
        return Err(MermaidError::Rasterize(
            "merrow did not return PNG output".to_string(),
        ));
    };
    if max_height_px > 0 && png.height_px > max_height_px {
        return Err(MermaidError::Rasterize(format!(
            "rendered height {}px exceeds max_height_px {}",
            png.height_px, max_height_px
        )));
    }
    let max_pixels = u64::from(MAX_OUTPUT_MEGAPIXELS) * 1_000_000;
    if u64::from(png.width_px) * u64::from(png.height_px) > max_pixels {
        return Err(MermaidError::Rasterize(format!(
            "rendered dimensions {}x{} exceed {} MP limit",
            png.width_px, png.height_px, MAX_OUTPUT_MEGAPIXELS
        )));
    }
    Ok(RenderedDiagram {
        png: png.png,
        width_px: png.width_px,
        height_px: png.height_px,
        columns: png.columns,
        rows: png.rows,
    })
}

fn map_merrow_error(err: merrow::MerrowError) -> MermaidError {
    match err.code {
        merrow::ErrorCode::Syntax => MermaidError::Parse(err.to_string()),
        merrow::ErrorCode::UnsupportedDiagram | merrow::ErrorCode::Limit => {
            MermaidError::Unsupported(err.to_string())
        }
        merrow::ErrorCode::TooWide => MermaidError::Layout(err.to_string()),
        merrow::ErrorCode::Raster => MermaidError::Rasterize(err.to_string()),
    }
}
