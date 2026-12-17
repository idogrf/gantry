//! PDF pages for the preview pane: load a document, read its page sizes, render one page to a bitmap.

use std::sync::Arc;

use hayro::hayro_interpret::InterpreterSettings;
use hayro::hayro_syntax::{LoadPdfError, Pdf};
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::vello_cpu::peniko::ImageAlphaType;
use hayro::{PixmapSettings, RenderCache, RenderSettings, render};

/// The most pixels one rendered page may have.
pub const MAX_PAGE_PIXELS: u64 = 16_000_000;
/// The longest side, in pixels, one rendered page may have: the largest texture older GPUs take.
pub const MAX_PAGE_SIDE: u32 = 8_192;
/// The most pages a PDF may have to be shown.
pub const MAX_PAGES: usize = 10_000;

/// Why a PDF could not be opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadError {
    /// The file is encrypted and needs a password.
    Encrypted,
    /// The file is damaged or not a PDF.
    Broken(String),
}

/// A rendered page: opaque RGBA, 8 bits per channel, rows top to bottom, on a white background.
///
/// Every pixel has alpha 255, so premultiplied and straight alpha are the same bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bitmap {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// `width * height * 4` bytes of RGBA.
    pub rgba: Vec<u8>,
}

/// A parsed PDF document.
pub struct PdfDoc {
    pdf: Pdf,
}

impl PdfDoc {
    /// Parse a PDF from its bytes.
    ///
    /// # Errors
    ///
    /// `Encrypted` when the file needs a password, `Broken` when it cannot be parsed.
    pub fn load(bytes: Arc<[u8]>) -> Result<PdfDoc, LoadError> {
        match Pdf::new(Arc::new(bytes)) {
            Ok(pdf) => Ok(PdfDoc { pdf }),
            Err(LoadPdfError::Decryption(_)) => Err(LoadError::Encrypted),
            Err(e) => Err(LoadError::Broken(e.to_string())),
        }
    }

    /// Return every page's size in points, after rotation.
    pub fn page_sizes(&self) -> Vec<(f32, f32)> {
        self.pdf.pages().iter().map(|p| p.render_dimensions()).collect()
    }

    /// Render one page (0-based) about `width_px` wide, within the size limits of [`clamp_render_size`].
    ///
    /// # Errors
    ///
    /// A message when the page does not exist or has no usable size.
    pub fn render(&self, page: usize, width_px: u32) -> Result<Bitmap, String> {
        let pages = self.pdf.pages();
        let page = pages.get(page).ok_or_else(|| format!("page {} does not exist", page + 1))?;
        let (pw, ph) = page.render_dimensions();
        let (w, h) = clamp_render_size((pw, ph), width_px).ok_or("page has no size")?;
        // The renderer truncates `size * scale` to whole pixels; the half pixel keeps float error from losing one.
        let settings =
            PixmapSettings { x_scale: (w as f32 + 0.5) / pw, y_scale: (h as f32 + 0.5) / ph, bg_color: WHITE };
        let pixmap =
            render(page, &RenderCache::new(), &InterpreterSettings::default(), &RenderSettings::default(), &settings);
        let (width, height) = (u32::from(pixmap.width()), u32::from(pixmap.height()));
        Ok(Bitmap { width, height, rgba: pixmap.take_rgba8(ImageAlphaType::AlphaPremultiplied) })
    }
}

/// Return the pixel size to render a page of `page_pt` points at about `width_px` wide.
///
/// Keeps the page's aspect ratio and shrinks the result to fit [`MAX_PAGE_PIXELS`] and [`MAX_PAGE_SIDE`].
/// `None` for a zero or non-finite size, or a zero width.
pub fn clamp_render_size(page_pt: (f32, f32), width_px: u32) -> Option<(u32, u32)> {
    let (pw, ph) = (f64::from(page_pt.0), f64::from(page_pt.1));
    if !(pw.is_finite() && ph.is_finite() && pw > 0.0 && ph > 0.0) || width_px == 0 {
        return None;
    }
    let w = f64::from(width_px);
    let h = w * ph / pw;
    let side = f64::from(MAX_PAGE_SIDE) / w.max(h);
    let area = (MAX_PAGE_PIXELS as f64 / (w * h)).sqrt();
    let f = side.min(area).min(1.0);
    let clamp = |v: f64| (v * f).floor().clamp(1.0, f64::from(MAX_PAGE_SIDE)) as u32;
    Some((clamp(w), clamp(h)))
}

/// A one-page 200x100 pt PDF with a filled black rectangle, xref offsets computed (test support).
#[doc(hidden)]
pub fn tiny_pdf() -> Vec<u8> {
    let content = "0 0 0 rg 20 20 100 50 re f";
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Contents 4 0 R >>".to_string(),
        format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
    ];
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
    }
    let xref = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes());
    for o in offsets {
        out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objects.len() + 1).as_bytes(),
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_keeps_small_pages() {
        assert_eq!(clamp_render_size((612., 792.), 1224), Some((1224, 1584)));
    }

    #[test]
    fn clamp_caps_pixels() {
        let (w, h) = clamp_render_size((612., 792.), 8000).unwrap();
        assert!(u64::from(w) * u64::from(h) <= MAX_PAGE_PIXELS);
        let want_h = f64::from(w) * 792. / 612.;
        assert!((f64::from(h) - want_h).abs() <= 1.0);
    }

    #[test]
    fn clamp_caps_side() {
        let (w, h) = clamp_render_size((10., 100_000.), 100).unwrap();
        assert!(h <= MAX_PAGE_SIDE && w >= 1);
    }

    #[test]
    fn clamp_side_is_8192() {
        assert_eq!(MAX_PAGE_SIDE, 8_192);
        let (w, h) = clamp_render_size((100., 1.), 10_000).unwrap();
        assert!((8_191..=MAX_PAGE_SIDE).contains(&w) && h <= 82, "{w} x {h}");
    }

    #[test]
    fn zero_size_page_renders_nothing() {
        assert_eq!(clamp_render_size((0., 792.), 100), None);
        assert_eq!(clamp_render_size((f32::NAN, 1.), 100), None);
    }

    #[test]
    fn loads_and_renders_a_tiny_pdf() {
        let doc = PdfDoc::load(tiny_pdf().into()).unwrap();
        assert_eq!(doc.page_sizes(), vec![(200., 100.)]);
        let bmp = doc.render(0, 400).unwrap();
        assert_eq!((bmp.width, bmp.height), (400, 200));
        assert_eq!(bmp.rgba.len(), 400 * 200 * 4);
        assert!(bmp.rgba.chunks(4).any(|p| p[0] < 50 && p[1] < 50 && p[2] < 50 && p[3] == 255));
    }

    #[test]
    fn garbage_is_broken() {
        assert!(matches!(PdfDoc::load(b"not a pdf".to_vec().into()), Err(LoadError::Broken(_))));
    }

    #[test]
    fn render_out_of_range_page_fails() {
        let doc = PdfDoc::load(tiny_pdf().into()).unwrap();
        assert!(doc.render(5, 100).is_err());
    }
}
