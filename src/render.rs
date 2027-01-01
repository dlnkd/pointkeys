//! Drawing with tiny-skia: rounded rectangles, and text from the outlines in
//! the interface font, or in another font for a character that it lacks.

use std::collections::HashMap;
use std::path::PathBuf;

use tiny_skia::{BlendMode, FillRule, Mask, Paint, PathBuilder, Pixmap, PixmapMut, PixmapPaint, PremultipliedColorU8, Rect, Transform};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rgba(pub u8, pub u8, pub u8, pub u8);

/// The glyph cache's bitmaps may take this much before it starts over. A
/// frame needs about 150 glyphs, but each label size is cached apart, so a
/// long resize drag at 200% would otherwise fill about 10 MB.
const GLYPH_CACHE_BYTES: usize = 2 << 20;

pub struct Renderer {
    font: Option<Font>,
    /// Fonts for the characters that `font` lacks, and which of them has
    /// each such character, if any (see `other_font`).
    others: Vec<Font>,
    other_for: HashMap<char, Option<usize>>,
    glyphs: HashMap<(char, u32), (Metrics, Vec<u8>)>,
    glyph_bytes: usize,
}

/// A picture on a key: the logo of the application launcher, on Super.
pub struct Picture {
    image: Pixmap,
    /// One shade of grey all over, as an icon made for a panel is: Plasma's
    /// own logo comes dark grey. A panel draws such an icon in the colour of
    /// its text, and so does a key, or it wouldn't show on a dark one. A logo
    /// with a colour keeps it, also if it's the only one (Arch's blue).
    grey: bool,
}

impl Picture {
    /// From PNG data. One that is larger than `largest` pixels is made that
    /// size once, so that drawing never has to go through a huge image.
    pub fn from_png(png: &[u8], largest: u32) -> Option<Picture> {
        // The PNG IHDR specifies the decoded dimensions in big-endian
        // order. A launcher icon never needs more than four megapixels.
        if !png.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR") {
            return None;
        }
        let width = u32::from_be_bytes(png.get(16..20)?.try_into().ok()?);
        let height = u32::from_be_bytes(png.get(20..24)?.try_into().ok()?);
        if width.checked_mul(height)? > 2048 * 2048 {
            return None;
        }
        let image = Pixmap::decode_png(png).ok()?;
        let image = if image.width().max(image.height()) > largest { shrunk(&image, largest)? } else { image };
        let mut solid = image.pixels().iter().filter(|pixel| pixel.alpha() > 127).map(|pixel| pixel.demultiply());
        // With nothing solid in it, there is nothing to show.
        let first = solid.next()?;
        let near = |a: u8, b: u8| a.abs_diff(b) <= 24;
        let grey = near(first.red(), first.green())
            && near(first.green(), first.blue())
            && solid.all(|c| near(c.red(), first.red()) && near(c.green(), first.green()) && near(c.blue(), first.blue()));
        Some(Picture { image, grey })
    }

    /// Draw it centred on (cx, cy), its longer side `size` pixels: in `ink`
    /// if it is grey, and in its own colours if not.
    pub fn draw(&self, pixmap: &mut PixmapMut, cx: f32, cy: f32, size: f32, ink: Rgba) {
        let Some(mut small) = shrunk(&self.image, size.round() as u32) else { return };
        if self.grey {
            for pixel in small.pixels_mut() {
                let alpha = u32::from(pixel.alpha()) * u32::from(ink.3) / 255;
                let part = |channel: u8| (u32::from(channel) * alpha / 255) as u8;
                *pixel = PremultipliedColorU8::from_rgba(part(ink.0), part(ink.1), part(ink.2), alpha as u8).unwrap_or(*pixel);
            }
        }
        let (left, top) = (cx - small.width() as f32 / 2.0, cy - small.height() as f32 / 2.0);
        pixmap.draw_pixmap(left.round() as i32, top.round() as i32, small.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
    }
}

/// `image` with its longer side `size` pixels, or as it is if that is more
/// than it has. Each pixel is the average of those it stands for: scaling
/// that looks at a few of them makes a small logo ragged.
fn shrunk(image: &Pixmap, size: u32) -> Option<Pixmap> {
    let (width, height) = (image.width(), image.height());
    let size = size.min(width.max(height));
    let (w, h) = ((width * size / width.max(height)).max(1), (height * size / width.max(height)).max(1));
    let mut small = Pixmap::new(w, h)?;
    let from = image.pixels();
    for (i, pixel) in small.pixels_mut().iter_mut().enumerate() {
        let (x, y) = (i as u32 % w, i as u32 / w);
        let (columns, rows) = (x * width / w..(x + 1) * width / w, y * height / h..(y + 1) * height / h);
        let count = columns.len() as u32 * rows.len() as u32;
        let mut sum = [0u32; 4];
        for part in rows.flat_map(|row| &from[(row * width + columns.start) as usize..(row * width + columns.end) as usize]) {
            for (sum, channel) in sum.iter_mut().zip([part.red(), part.green(), part.blue(), part.alpha()]) {
                *sum += u32::from(channel);
            }
        }
        let [red, green, blue, alpha] = sum.map(|sum| (sum / count) as u8);
        *pixel = PremultipliedColorU8::from_rgba(red, green, blue, alpha)?;
    }
    Some(small)
}

/// Where a glyph's bitmap goes from the pen on the baseline, in pixels: its
/// left and bottom edge, with y going up. And how far the pen moves on.
#[derive(Clone, Copy, Debug, Default)]
struct Metrics {
    xmin: i32,
    ymin: i32,
    width: usize,
    height: usize,
    advance_width: f32,
}

/// A font file. Glyphs are drawn one at a time, from their outlines: a
/// keyboard shows about 150 of them, and a library that prepares every glyph
/// of a font takes 10 MB of memory for Noto Sans and 320 MB for Noto Sans CJK.
struct Font {
    path: PathBuf,
    /// Which font of a collection (.ttc).
    index: u32,
    data: Vec<u8>,
}

impl Font {
    fn face(&self) -> Option<ttf_parser::Face<'_>> {
        ttf_parser::Face::parse(&self.data, self.index).ok()
    }

    fn has(&self, ch: char) -> bool {
        self.face().is_some_and(|face| face.glyph_index(ch).is_some())
    }

    /// How far the font goes above and below (negative) the baseline.
    fn ascent_and_descent(&self, px: f32) -> Option<(f32, f32)> {
        let face = self.face()?;
        let scale = px / f32::from(face.units_per_em());
        Some((f32::from(face.ascender()) * scale, f32::from(face.descender()) * scale))
    }

    /// Where the bitmap of `ch` goes, and how much of each pixel the glyph
    /// covers. A character that the font lacks gives its empty box.
    fn glyph(&self, ch: char, px: f32) -> Option<(Metrics, Vec<u8>)> {
        let face = self.face()?;
        let id = face.glyph_index(ch).unwrap_or(ttf_parser::GlyphId(0));
        let scale = px / f32::from(face.units_per_em());
        let advance_width = f32::from(face.glyph_hor_advance(id).unwrap_or(0)) * scale;
        let mut outline = Outline(PathBuilder::new());
        // No outline: nothing shows for this character (a zero-width joiner).
        let Some(bounds) = face.outline_glyph(id, &mut outline) else {
            return Some((Metrics { advance_width, ..Metrics::default() }, Vec::new()));
        };
        let (xmin, ymin) = ((f32::from(bounds.x_min) * scale).floor(), (f32::from(bounds.y_min) * scale).floor());
        let width = ((f32::from(bounds.x_max) * scale).ceil() - xmin) as usize;
        let height = ((f32::from(bounds.y_max) * scale).ceil() - ymin) as usize;
        // tiny-skia places an edge to a quarter of a pixel, which makes the
        // thin strokes of a small letter uneven. So fill it at four times the
        // size, and average.
        const FINER: usize = 4;
        let mut mask = Mask::new((width * FINER) as u32, (height * FINER) as u32)?;
        let zoom = scale * FINER as f32;
        // Font units go up from the baseline, and a bitmap's rows go down.
        let to_bitmap = Transform::from_row(zoom, 0.0, 0.0, -zoom, -xmin * FINER as f32, (ymin + height as f32) * FINER as f32);
        mask.fill_path(&outline.0.finish()?, FillRule::Winding, true, to_bitmap);
        let fine = mask.data();
        let coverage = (0..width * height)
            .map(|i| {
                let (left, top) = (i % width * FINER, i / width * FINER);
                let rows = (top..top + FINER).map(|y| &fine[y * width * FINER + left..][..FINER]);
                (rows.flatten().map(|&c| usize::from(c)).sum::<usize>() / (FINER * FINER)) as u8
            })
            .collect();
        let metrics = Metrics { xmin: xmin as i32, ymin: ymin as i32, width, height, advance_width };
        Some((metrics, coverage))
    }
}

/// A glyph's outline as a path that tiny-skia can fill.
struct Outline(PathBuilder);

impl ttf_parser::OutlineBuilder for Outline {
    fn move_to(&mut self, x: f32, y: f32) {
        self.0.move_to(x, y);
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.0.line_to(x, y);
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.0.quad_to(x1, y1, x, y);
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.0.cubic_to(x1, y1, x2, y2, x, y);
    }
    fn close(&mut self) {
        self.0.close();
    }
}

/// A font that has `ch`, other than those in `tried`. Fontconfig lists the
/// fonts that have a character first, in the order it prefers them for the
/// interface, so if none of the first few has it, none does.
fn find_font_with(ch: char, tried: &[Font]) -> Option<Font> {
    let pattern = format!("sans-serif:weight=medium:charset={:x}", u32::from(ch));
    let list = std::process::Command::new("fc-match").args(["-s", "-f", "%{file}\t%{index}\n", &pattern]).output().ok()?;
    String::from_utf8(list.stdout).ok()?.lines().take(4).find_map(|line| {
        let (path, index) = line.split_once('\t')?;
        // The upper half of the index is a variable font's named style.
        let (path, index) = (PathBuf::from(path), index.parse::<u32>().ok()? & 0xffff);
        if tried.iter().any(|font| font.path == path && font.index == index) {
            return None;
        }
        let font = Font { data: std::fs::read(&path).ok()?, path, index };
        font.has(ch).then_some(font)
    })
}

/// More glyphs than a font for the interface has: Noto Sans has 3,300 and
/// DejaVu Sans 6,300, a Korean font 20,000 or more.
const MANY_GLYPHS: u16 = 10_000;

/// Try the system's preferred UI fonts in order. A readable font file
/// may still have no outlines, only bitmaps.
fn find_font() -> Option<Font> {
    let paths = std::process::Command::new("fc-match")
        .args(["-s", "-f", "%{file}\n", "sans-serif:weight=medium"])
        .output()
        .ok()
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .unwrap_or_default();
    let fallbacks = [
        "/usr/share/fonts/google-noto-vf/NotoSans[wght].ttf",
        "/usr/share/fonts/google-noto/NotoSans-Regular.ttf",
        "/usr/share/fonts/dejavu-sans-fonts/DejaVuSans.ttf",
        "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    ];
    // A system set to Chinese, Japanese or Korean lists its own font first,
    // and that has the Latin letters too. But the whole file is kept in
    // memory, and Noto Sans CJK's is about 20 MB. Keep such a font for when no
    // other will do: what it alone has is found when a key needs it (see
    // `other_font`).
    let mut large = None;
    for path in paths.lines().chain(fallbacks) {
        let Ok(data) = std::fs::read(path) else { continue };
        let font = Font { path: path.into(), index: 0, data };
        let Some(face) = font.face() else { continue };
        // After the first match, fontconfig's list goes on to fonts for other
        // scripts (Noto Sans Arabic has digits but no letters): skip those.
        let drawable = |c| face.glyph_index(c).is_some_and(|id| face.glyph_bounding_box(id).is_some());
        if !"aA".chars().all(drawable) {
            continue;
        }
        if face.number_of_glyphs() <= MANY_GLYPHS {
            return Some(font);
        }
        large.get_or_insert(font);
    }
    large
}

impl Renderer {
    pub fn new() -> Self {
        let font = find_font();
        if font.is_none() {
            eprintln!("pointkeys: no font found; labels will be missing");
        }
        Renderer { font, others: Vec::new(), other_for: HashMap::new(), glyphs: HashMap::new(), glyph_bytes: 0 }
    }

    pub fn has_glyph(&self, ch: char) -> bool {
        self.font.as_ref().is_some_and(|font| font.has(ch))
    }

    #[allow(clippy::too_many_arguments)] // drawing primitives: a rect is four numbers
    pub fn fill_round_rect(&self, pixmap: &mut PixmapMut, x: f32, y: f32, w: f32, h: f32, r: f32, color: Rgba) {
        let Some(path) = round_rect(x, y, w, h, r) else { return };
        let mut paint = Paint::default();
        paint.set_color_rgba8(color.0, color.1, color.2, color.3);
        paint.anti_alias = true;
        pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
    }

    /// Like `fill_round_rect`, but replaces what is below instead of covering
    /// it, so the panel doesn't show through a see-through key and make it
    /// more solid.
    #[allow(clippy::too_many_arguments)] // drawing primitives: a rect is four numbers
    pub fn replace_round_rect(&self, pixmap: &mut PixmapMut, x: f32, y: f32, w: f32, h: f32, r: f32, color: Rgba) {
        let Some(path) = round_rect(x, y, w, h, r) else { return };
        let mut paint = Paint { blend_mode: BlendMode::Source, ..Default::default() };
        paint.set_color_rgba8(color.0, color.1, color.2, color.3);
        paint.anti_alias = true;
        pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
    }

    #[allow(clippy::too_many_arguments)] // drawing primitives: a rect is four numbers
    pub fn stroke_round_rect(&self, pixmap: &mut PixmapMut, x: f32, y: f32, w: f32, h: f32, r: f32, width: f32, color: Rgba) {
        let Some(path) = round_rect(x, y, w, h, r) else { return };
        let mut paint = Paint::default();
        paint.set_color_rgba8(color.0, color.1, color.2, color.3);
        paint.anti_alias = true;
        let stroke = tiny_skia::Stroke { width, ..Default::default() };
        pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }

    /// Filled polygon (used for arrow icons, which many UI fonts lack).
    pub fn fill_polygon(&self, pixmap: &mut PixmapMut, points: &[(f32, f32)], color: Rgba) {
        let mut pb = PathBuilder::new();
        for (i, &(x, y)) in points.iter().enumerate() {
            if i == 0 { pb.move_to(x, y) } else { pb.line_to(x, y) }
        }
        pb.close();
        let Some(path) = pb.finish() else { return };
        let mut paint = Paint::default();
        paint.set_color_rgba8(color.0, color.1, color.2, color.3);
        paint.anti_alias = true;
        pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
    }

    pub fn line(&self, pixmap: &mut PixmapMut, from: (f32, f32), to: (f32, f32), width: f32, color: Rgba) {
        let mut pb = PathBuilder::new();
        pb.move_to(from.0, from.1);
        pb.line_to(to.0, to.1);
        let Some(path) = pb.finish() else { return };
        let mut paint = Paint::default();
        paint.set_color_rgba8(color.0, color.1, color.2, color.3);
        paint.anti_alias = true;
        let stroke = tiny_skia::Stroke { width, line_cap: tiny_skia::LineCap::Round, ..Default::default() };
        pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }

    pub fn text_width(&mut self, text: &str, px: f32) -> f32 {
        text.chars().map(|ch| self.glyph(ch, px).0.advance_width).sum()
    }

    /// Draw `text` centred in the given box, shrinking it to fit if needed.
    #[allow(clippy::too_many_arguments)] // drawing primitives: a rect is four numbers
    pub fn text_centered(&mut self, pixmap: &mut PixmapMut, text: &str, cx: f32, cy: f32, max_w: f32, px: f32, color: Rgba) {
        if self.font.is_none() {
            return;
        }
        let mut px = px;
        let width = self.text_width(text, px);
        if width > max_w && width > 0.0 {
            px = (px * max_w / width).max(6.0);
        }
        let line = self.font.as_ref().and_then(|font| font.ascent_and_descent(px));
        let (ascent, descent) = line.unwrap_or((px * 0.8, -px * 0.2));
        let baseline = cy + (ascent + descent) / 2.0;
        let mut pen_x = cx - self.text_width(text, px) / 2.0;
        for ch in text.chars() {
            let (metrics, bitmap) = self.glyph(ch, px);
            // A mark that goes on another letter (a Thai or Arabic vowel
            // sign) has no width of its own, and is drawn before the pen: on
            // a key by itself it would sit left of the middle.
            let left = if metrics.advance_width == 0.0 { -(metrics.width as f32) / 2.0 } else { metrics.xmin as f32 };
            let gx = (pen_x + left).round() as i32;
            let gy = (baseline - metrics.height as f32 - metrics.ymin as f32).round() as i32;
            blend_coverage(pixmap, gx, gy, metrics.width, metrics.height, bitmap, color);
            pen_x += metrics.advance_width;
        }
    }

    /// Which of `others` has `ch`, a character that the interface font
    /// lacks: with Noto Sans, every letter of a Hebrew, Arabic or Thai
    /// layout. Fontconfig is asked once for a character at most, and not at
    /// all if a font found before has it too, as for the rest of an alphabet.
    fn other_font(&mut self, ch: char) -> Option<usize> {
        if let Some(&known) = self.other_for.get(&ch) {
            return known;
        }
        let found = self.others.iter().position(|font| font.has(ch)).or_else(|| {
            self.others.push(find_font_with(ch, &self.others)?);
            Some(self.others.len() - 1)
        });
        self.other_for.insert(ch, found);
        found
    }

    fn glyph(&mut self, ch: char, px: f32) -> &(Metrics, Vec<u8>) {
        let key = (ch, (px * 4.0).round() as u32);
        if !self.glyphs.contains_key(&key) {
            // If no font has it, this is the interface font's empty box.
            let other = if self.has_glyph(ch) { None } else { self.other_font(ch) };
            let font = other.map(|i| &self.others[i]).or(self.font.as_ref());
            let glyph = font.and_then(|font| font.glyph(ch, px)).unwrap_or_default();
            // Full: start over. What the next frames draw is rasterized again,
            // which takes well under a millisecond.
            if self.glyph_bytes + glyph.1.len() > GLYPH_CACHE_BYTES {
                self.glyphs.clear();
                self.glyphs.shrink_to(256);
                self.glyph_bytes = 0;
            }
            self.glyph_bytes += glyph.1.len();
            self.glyphs.insert(key, glyph);
        }
        &self.glyphs[&key]
    }
}

fn round_rect(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    let r = r.min(w / 2.0).min(h / 2.0).max(0.0);
    if r == 0.0 {
        return Some(PathBuilder::from_rect(Rect::from_xywh(x, y, w, h)?));
    }
    // Cubic approximation of quarter circles.
    let k = r * 0.552_284_8;
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}

/// Source-over blend a coverage mask in `color` onto the premultiplied pixmap.
fn blend_coverage(pixmap: &mut PixmapMut, x0: i32, y0: i32, w: usize, h: usize, coverage: &[u8], color: Rgba) {
    let (pw, ph) = (pixmap.width() as i32, pixmap.height() as i32);
    let data = pixmap.data_mut();
    for row in 0..h as i32 {
        let y = y0 + row;
        if y < 0 || y >= ph {
            continue;
        }
        for col in 0..w as i32 {
            let x = x0 + col;
            if x < 0 || x >= pw {
                continue;
            }
            let cov = coverage[(row as usize) * w + col as usize] as u32;
            if cov == 0 {
                continue;
            }
            let a = cov * color.3 as u32 / 255;
            let i = ((y * pw + x) * 4) as usize;
            let inv = 255 - a;
            data[i] = ((color.0 as u32 * a + data[i] as u32 * inv) / 255) as u8;
            data[i + 1] = ((color.1 as u32 * a + data[i + 1] as u32 * inv) / 255) as u8;
            data[i + 2] = ((color.2 as u32 * a + data[i + 2] as u32 * inv) / 255) as u8;
            data[i + 3] = (a + data[i + 3] as u32 * inv / 255) as u8;
        }
    }
}

/// Turn premultiplied RGBA (tiny-skia's order) into Wayland ARGB8888
/// (little-endian BGRA) in place, so the keyboard can be drawn straight into
/// the shared buffer without a second full-size image.
pub fn rgba_to_argb(buf: &mut [u8]) {
    for px in buf.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
}

#[cfg(test)]
mod tests {
    /// An outline has to come out where and as heavy as fontdue, a library
    /// for drawing text, draws the same glyph, or labels would sit off the
    /// centre of their keys. Checked wherever there is a font to check it with.
    #[test]
    fn an_outline_is_drawn_like_fontdue_draws_it() {
        // fc-match may put an unsupported face first. Try the rest of
        // its list too, or the test reports success without drawing.
        let file = std::process::Command::new("fc-match").args(["-s", "-f", "%{file}\n", "sans-serif"]).output();
        let paths = file.ok().and_then(|out| String::from_utf8(out.stdout).ok()).unwrap_or_default();
        let Some((font, other)) = paths.lines().find_map(|path| {
            let data = std::fs::read(path).ok()?;
            let face = ttf_parser::Face::parse(&data, 0).ok()?;
            face.glyph_index('a')?;
            let font = fontdue::Font::from_bytes(data.clone(), fontdue::FontSettings::default()).ok()?;
            Some((font, super::Font { path: path.into(), index: 0, data }))
        }) else {
            eprintln!("No suitable installed font for the outline comparison");
            return;
        };
        let ink = |bitmap: &[u8]| bitmap.iter().map(|&c| f32::from(c)).sum::<f32>() / 255.0;
        for ch in ['a', 'g', 'W', '@', '.', '|', 'l', 'i', '1', '-', '~'] {
            if font.lookup_glyph_index(ch) == 0 {
                continue;
            }
            for px in [11.0, 20.0, 37.5] {
                let (theirs, their_bitmap) = font.rasterize(ch, px);
                let (ours, our_bitmap) = other.glyph(ch, px).expect("an outline");
                let at = format!("{ch:?} at {px} px: {ours:?}, fontdue {theirs:?}");
                assert!((ours.advance_width - theirs.advance_width).abs() < 0.01, "{at}");
                // The same edges, to the pixel that each rounds them to.
                let edges = |xmin: i32, ymin: i32, width: usize, height: usize| [xmin, xmin + width as i32, ymin, ymin + height as i32];
                let our_edges = edges(ours.xmin, ours.ymin, ours.width, ours.height);
                let their_edges = edges(theirs.xmin, theirs.ymin, theirs.width, theirs.height);
                assert!(our_edges.iter().zip(their_edges).all(|(a, b)| (a - b).abs() <= 1), "{at}");
                assert_eq!(our_bitmap.len(), ours.width * ours.height, "{at}");
                let (a, b) = (ink(&our_bitmap), ink(&their_bitmap));
                assert!((a - b).abs() <= 0.5 + b * 0.04, "{a} and {b} pixels of ink for {at}");
            }
        }
    }

    /// A picture of `width` by `height` pixels as PNG data: `left` in its left half and `right` in the other.
    fn png(width: u32, height: u32, left: tiny_skia::Color, right: tiny_skia::Color) -> Vec<u8> {
        let mut image = tiny_skia::Pixmap::new(width, height).unwrap();
        for (half, colour) in [(0.0, left), (width as f32 / 2.0, right)] {
            let mut paint = tiny_skia::Paint::default();
            paint.set_color(colour);
            let half = tiny_skia::Rect::from_xywh(half, 0.0, width as f32 / 2.0, height as f32).unwrap();
            image.fill_rect(half, &paint, tiny_skia::Transform::identity(), None);
        }
        image.encode_png().unwrap()
    }

    /// The colour at (x, y) after `picture` is drawn 20 pixels large in the middle of 40 by 40 black pixels.
    fn drawn(picture: &super::Picture, x: u32, y: u32) -> (u8, u8, u8) {
        let mut key = tiny_skia::Pixmap::new(40, 40).unwrap();
        key.fill(tiny_skia::Color::BLACK);
        picture.draw(&mut key.as_mut(), 20.0, 20.0, 20.0, super::Rgba(250, 240, 230, 255));
        let pixel = key.pixel(x, y).unwrap();
        (pixel.red(), pixel.green(), pixel.blue())
    }

    #[test]
    fn a_grey_logo_is_drawn_in_the_colour_of_the_text() {
        use tiny_skia::Color;
        let (grey, clear) = (Color::from_rgba8(35, 38, 41, 255), Color::TRANSPARENT);
        // As Plasma's own logo comes: dark grey, for a light panel.
        let picture = super::Picture::from_png(&png(160, 160, grey, clear), 160).unwrap();
        assert!(picture.grey);
        assert_eq!(drawn(&picture, 15, 20), (250, 240, 230));
        // Its clear half, and the key around it, stay as they were.
        assert_eq!(drawn(&picture, 25, 20), (0, 0, 0));
        assert_eq!(drawn(&picture, 5, 20), (0, 0, 0));
        // One with colours of its own keeps them, and so does one with a
        // single colour that isn't grey.
        let picture =
            super::Picture::from_png(&png(160, 160, Color::from_rgba8(200, 0, 0, 255), Color::from_rgba8(0, 0, 200, 255)), 160).unwrap();
        assert!(!picture.grey);
        assert_eq!((drawn(&picture, 15, 20), drawn(&picture, 25, 20)), ((200, 0, 0), (0, 0, 200)));
        let blue = Color::from_rgba8(23, 147, 209, 255);
        let picture = super::Picture::from_png(&png(160, 160, blue, clear), 160).unwrap();
        assert_eq!((picture.grey, drawn(&picture, 15, 20)), (false, (23, 147, 209)));
        // Grey with something else isn't grey all over.
        assert!(!super::Picture::from_png(&png(160, 160, grey, blue), 160).unwrap().grey);
        // Nothing to show.
        assert!(super::Picture::from_png(&png(16, 16, clear, clear), 160).is_none());
        assert!(super::Picture::from_png(b"not a picture", 160).is_none());
    }

    #[test]
    fn large_launcher_images_are_skipped_before_resizing() {
        use tiny_skia::Color;
        let large = png(2049, 2048, Color::WHITE, Color::WHITE);
        assert!(super::Picture::from_png(&large, 160).is_none());
        assert!(super::Picture::from_png(&large[..21], 160).is_none());
    }

    #[test]
    fn a_picture_is_made_smaller_by_averaging() {
        use tiny_skia::Color;
        // A huge one is made smaller once, when it is read, and keeps its shape.
        let wide = super::Picture::from_png(&png(800, 400, Color::WHITE, Color::WHITE), 160).unwrap();
        assert_eq!((wide.image.width(), wide.image.height()), (160, 80));
        // Half black and half white: where both fall into one pixel, it is grey.
        let halves = tiny_skia::Pixmap::decode_png(&png(6, 2, Color::BLACK, Color::WHITE)).unwrap();
        let small = super::shrunk(&halves, 3).unwrap();
        assert_eq!((small.width(), small.height()), (3, 1));
        assert_eq!(small.pixels().iter().map(|pixel| pixel.red()).collect::<Vec<_>>(), [0, 127, 255]);
        // Never made larger than it is.
        assert_eq!(super::shrunk(&halves, 50).unwrap().width(), 6);
    }

    #[test]
    fn the_glyph_cache_stays_bounded_through_a_long_resize() {
        // Every label size a resize drag at 200% passes through, quarter-pixel steps.
        let mut r = super::Renderer::new();
        let mut px = 6.5_f32;
        while px <= 60.0 {
            for ch in (32u8..127).map(char::from) {
                r.glyph(ch, px);
            }
            px += 0.25;
        }
        let bitmaps: usize = r.glyphs.values().map(|(_, b)| b.len()).sum();
        assert_eq!(bitmaps, r.glyph_bytes);
        assert!(bitmaps <= super::GLYPH_CACHE_BYTES, "{bitmaps} bytes cached");
    }
}
