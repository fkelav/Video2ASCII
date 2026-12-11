#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resolution {
    Source,
    ShortEdge(u32),
    Explicit(u32, u32),
}

#[derive(Clone, Copy)]
pub struct ExportOptions<'a> {
    pub width: Option<u16>,
    pub resolution: Option<Resolution>,
    pub crop: Option<crate::geometry::CropRect>,
    pub dither: crate::render::Dither,
    pub gif_palette: GifPalette,
    pub glyph_mode: crate::render::GlyphMode,
    pub contrast: crate::render::ContrastMode,
    pub color_fit: crate::render::ColorFit,
    pub quality: crate::render::Quality,
    pub fps: f64,
    pub charset: &'a [u8],
    pub invert: bool,
    pub gray: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum GifPalette {
    #[default]
    Streaming,
    Fixed,
}
