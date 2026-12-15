//! The render cache: one `CellBlock` per cell, built lazily and evicted by budget.

use ansi_to_tui::IntoText;
use base64::Engine;
use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use ratatui_image::{
    picker::{Capability, Picker, ProtocolType},
    protocol::kitty::Kitty,
    sliced::{SignedPosition, SlicedImage, SlicedProtocol},
};
use serde_json::Value;
use syntect::{
    easy::HighlightLines,
    highlighting::{Theme, ThemeSet},
    parsing::{SyntaxDefinition, SyntaxReference, SyntaxSet, SyntaxSetBuilder},
    util::LinesWithEndings,
};
use unicode_width::UnicodeWidthChar;

use super::{
    ERROR_STYLE, GUTTER, OUTPUT_STYLE, STDERR_STYLE,
    block::{CellBlock, InlineImage, KITTY_TRANSMIT, KittyImage, queue_kitty_transmit},
    max_image_rows,
};
use crate::notebook::{Cell, Notebook, join_multiline};

/// Rendered content (see `CellBlock::cost`) kept before the least recently
/// seen cells are evicted. A notebook within it renders each cell once.
const RENDER_BUDGET: usize = 64 << 20;

#[cfg(test)]
thread_local! {
    /// Full cell renders, counted for the tests. Per thread, so per test:
    /// tests that run at the same time don't count into each other.
    pub(super) static RENDERS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub struct Rendered {
    pub(super) syntaxes: Syntaxes,
    pub(super) theme: Theme,
    pub(super) picker: Option<Picker>,
    /// Notebook directory: markdown image paths resolve relative to it.
    pub(super) dir: std::path::PathBuf,
    /// Code-cell language (syntect token: "python", "r", ...), from the
    /// notebook's language_info / kernelspec metadata.
    pub(super) lang: String,
    /// The kernel's pygments_lexer and codemirror_mode: tried when no syntax
    /// knows `lang` (a kernel for a language without a grammar names a close one).
    pub(super) lang_hints: Vec<String>,
    /// Body width blocks are wrapped to (0 until the first draw).
    pub(super) width: u16,
    pub blocks: Vec<CellBlock>,
    /// Frames drawn, for the blocks' `seen`.
    pub(super) frame: u64,
}

/// Kernel language recorded in the notebook: language_info.name (written by
/// jupyter from the kernel), else kernelspec.language, else python.
pub fn notebook_language(nb: &Notebook) -> String {
    let meta = nb.extra.get("metadata");
    let get = |a: &str, b: &str| meta?.get(a)?.get(b)?.as_str().map(str::to_lowercase);
    get("language_info", "name")
        .or_else(|| get("kernelspec", "language"))
        .unwrap_or_else(|| "python".into())
}

/// Raw cell destined for latex (nbconvert convention: metadata.format mime).
pub fn is_latex_raw(cell: &Cell) -> bool {
    cell.cell_type == "raw"
        && cell
            .extra
            .get("metadata")
            .and_then(|m| m.get("format"))
            .and_then(Value::as_str)
            .is_some_and(|f| f.contains("latex"))
}

/// Highlighting hints in a language_info besides its name: pygments_lexer,
/// then codemirror_mode (a string or {"name": ...}).
fn lexer_hints(info: Option<&Value>) -> Vec<String> {
    let Some(info) = info else { return Vec::new() };
    let mut hints = Vec::new();
    if let Some(p) = info.get("pygments_lexer").and_then(Value::as_str) {
        hints.push(p.to_lowercase());
    }
    let mode = info.get("codemirror_mode");
    if let Some(m) = mode.and_then(|m| m.as_str().or_else(|| m.get("name")?.as_str())) {
        hints.push(m.to_lowercase());
    }
    hints
}

/// `$XDG_CONFIG_HOME/jotter/syntaxes` (default `~/.config/jotter/syntaxes`):
/// extra `.sublime-syntax` grammars, as bat reads them. None in tests, so they
/// never depend on the user's config.
fn user_syntax_dir() -> Option<std::path::PathBuf> {
    if cfg!(test) {
        return None;
    }
    crate::config::path().and_then(|p| Some(p.parent()?.join("syntaxes")))
}

/// Code grammars: syntect's own set plus bat's (Julia, TOML, TypeScript, ...),
/// and the user's from their syntaxes folder. Kept as two sets: adding to the
/// prebuilt set would deserialize and re-link every bundled grammar at startup.
pub(super) struct Syntaxes {
    bundled: SyntaxSet,
    user: Option<SyntaxSet>,
}

impl Syntaxes {
    fn load() -> Self {
        Self::with_user_dir(user_syntax_dir())
    }

    pub(super) fn with_user_dir(dir: Option<std::path::PathBuf>) -> Self {
        Self { bundled: two_face::syntax::extra_newlines(), user: dir.and_then(user_set) }
    }

    /// The grammar for `token` (a name or an extension) and the set it belongs
    /// to, which highlighting needs. A user grammar wins over a bundled one.
    pub(super) fn find(&self, token: &str) -> Option<(&SyntaxReference, &SyntaxSet)> {
        self.user
            .iter()
            .chain([&self.bundled])
            .find_map(|set| Some((set.find_syntax_by_token(token)?, set)))
    }

    fn plain_text(&self) -> (&SyntaxReference, &SyntaxSet) {
        (self.bundled.find_syntax_plain_text(), &self.bundled)
    }
}

/// Every `.sublime-syntax` file under `dir`, in name order, as a set of its
/// own. A file that fails to read or parse is skipped with a warning; the
/// rest still load. None when there are none.
fn user_set(dir: std::path::PathBuf) -> Option<SyntaxSet> {
    if !dir.is_dir() {
        return None;
    }
    let mut files = Vec::new();
    syntax_files(&dir, &mut files);
    let mut builder = SyntaxSetBuilder::new();
    let mut any = false;
    for path in files {
        let loaded = std::fs::read_to_string(&path).map_err(|e| e.to_string()).and_then(|s| {
            let stem = path.file_stem().and_then(|x| x.to_str());
            SyntaxDefinition::load_from_str(&s, true, stem).map_err(|e| e.to_string())
        });
        match loaded {
            Ok(syntax) => {
                builder.add(syntax);
                any = true;
            }
            Err(e) => log::warn!("skipping the grammar {}: {e}", path.display()),
        }
    }
    any.then(|| builder.build())
}

/// The `.sublime-syntax` files under `dir`, subfolders included, sorted.
fn syntax_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        log::warn!("cannot read the grammar folder {}", dir.display());
        return;
    };
    let mut paths: Vec<_> = entries.filter_map(|e| Some(e.ok()?.path())).collect();
    paths.sort();
    for p in paths {
        if p.is_dir() {
            syntax_files(&p, out);
        } else if p.extension().is_some_and(|e| e == "sublime-syntax") {
            out.push(p);
        }
    }
}

impl Rendered {
    pub fn build(nb: &Notebook, picker: Option<Picker>, dir: std::path::PathBuf) -> Self {
        let syntaxes = Syntaxes::load();
        let mut themes = ThemeSet::load_defaults().themes;
        let theme = themes
            .remove(&crate::config::get().theme)
            .or_else(|| themes.remove("base16-ocean.dark"))
            .expect("bundled theme");
        let mut r = Self {
            syntaxes,
            theme,
            picker,
            dir,
            lang: notebook_language(nb),
            lang_hints: lexer_hints(nb.extra.get("metadata").and_then(|m| m.get("language_info"))),
            width: 0,
            blocks: Vec::new(),
            frame: 0,
        };
        r.blocks = nb.cells.iter().map(|_| CellBlock::empty()).collect();
        r
    }

    /// The terminal's graphics, once it has been asked (None: no images).
    pub fn set_picker(&mut self, picker: Option<Picker>) {
        self.picker = picker;
    }

    /// Lay every block out for `width`: rendered blocks rewrap, the rest get
    /// measured by a layout pass. Only blocks laid out for another width do
    /// work, so steady-state frames pay nothing.
    pub fn relayout(&mut self, width: u16, nb: &Notebook) {
        self.width = width;
        for (i, cell) in nb.cells.iter().enumerate().take(self.blocks.len()) {
            let b = &self.blocks[i];
            if b.laid_for == Some(width) {
                continue;
            }
            // an image fitted to the old width (or too wide for the new one)
            // changes size: back to a measured block, re-rendered when seen
            let refit = b
                .images
                .iter()
                .any(|im| im.want.is_some_and(|px| self.shown_px(px, false) != Some(im.px)));
            if b.rendered && refit {
                let new = self.render_cell(cell, b.full_images, true);
                self.replace(i, new);
            } else if b.rendered {
                self.blocks[i].rewrap(width);
            } else {
                let rows = self.render_cell(cell, b.full_images, true).rows;
                let b = &mut self.blocks[i];
                (b.rows, b.laid_for) = (rows, Some(width));
            }
        }
    }

    /// Give block `idx` its content, if it has none. Returns whether it rendered.
    pub fn ensure(&mut self, idx: usize, cell: &Cell) -> bool {
        if self.blocks[idx].rendered {
            return false;
        }
        #[cfg(test)]
        RENDERS.set(RENDERS.get() + 1);
        let new = self.render_cell(cell, self.blocks[idx].full_images, false);
        self.replace(idx, new);
        true
    }

    /// Keep rendered content until it exceeds `RENDER_BUDGET`, then drop the
    /// blocks seen least recently (never those `keep` accepts: the render
    /// window). Distance-based eviction re-rendered every cell on each sweep
    /// through a long notebook (and re-sent every kitty image); with a budget,
    /// a notebook that fits stays rendered once it has been seen.
    pub fn evict(&mut self, keep: impl Fn(usize) -> bool) {
        let mut total: usize = self.blocks.iter().filter(|b| b.rendered).map(CellBlock::cost).sum();
        if total <= RENDER_BUDGET {
            return;
        }
        let mut old: Vec<usize> =
            (0..self.blocks.len()).filter(|&i| self.blocks[i].rendered && !keep(i)).collect();
        old.sort_by_key(|&i| self.blocks[i].seen);
        for i in old {
            if total <= RENDER_BUDGET {
                break;
            }
            total -= self.blocks[i].cost();
            self.blocks[i].evict();
        }
    }

    /// Install `new` at `idx`, keeping the viewport position, image sizing,
    /// timing and anchoring height of the block it replaces.
    fn replace(&mut self, idx: usize, mut new: CellBlock) {
        let old = &self.blocks[idx];
        new.out_scroll = old.out_scroll;
        new.collapsed = old.collapsed;
        new.elapsed = old.elapsed;
        new.full_images = old.full_images;
        new.last_h = old.last_h;
        new.seen = old.seen;
        self.blocks[idx] = new;
    }

    /// Kernel language became known (new notebook): affects later renders.
    pub fn set_language(&mut self, lang: &str) {
        self.lang = lang.to_lowercase();
    }

    /// The kernel's language_info arrived: its name, and its lexer hints.
    pub fn set_language_info(&mut self, info: &Value) {
        if let Some(name) = info["name"].as_str() {
            self.set_language(name);
        }
        self.lang_hints = lexer_hints(Some(info));
    }

    /// Syntax token for code cells: the language if a grammar knows it, else
    /// the first lexer hint one knows.
    fn code_lang(&self) -> &str {
        if self.syntaxes.find(&self.lang).is_some() {
            return &self.lang;
        }
        self.lang_hints.iter().find(|h| self.syntaxes.find(h).is_some()).map_or(&self.lang, |h| h)
    }

    /// Highlighting token for a cell's source.
    pub(super) fn cell_lang(&self, cell: &Cell) -> &str {
        match cell.cell_type.as_str() {
            "code" => self.code_lang(),
            "markdown" => "md",
            _ => "txt",
        }
    }

    /// File extension for the `E` external-edit temp file of `cell`, so
    /// $EDITOR picks the right filetype ("py", "R", "jl", ...).
    pub fn edit_suffix(&self, cell: &Cell) -> String {
        let token = self.cell_lang(cell);
        self.syntaxes
            .find(token)
            .and_then(|(s, _)| s.file_extensions.first().cloned())
            .unwrap_or_else(|| match cell.cell_type.as_str() {
                "code" => token.to_string(),
                _ => "txt".into(),
            })
    }

    /// The cell changed: re-render it if it has content (it is on or near
    /// the screen), else only re-measure it.
    pub fn rebuild_cell(&mut self, idx: usize, cell: &Cell) {
        let old = &self.blocks[idx];
        let new = self.render_cell(cell, old.full_images, !old.rendered);
        self.replace(idx, new);
    }

    pub fn insert_cell(&mut self, idx: usize) {
        self.blocks.insert(idx, CellBlock::empty());
    }

    pub fn remove_cell(&mut self, idx: usize) {
        self.blocks.remove(idx);
    }

    pub fn swap_cells(&mut self, a: usize, b: usize) {
        self.blocks.swap(a, b);
    }

    /// Re-render every cell (external reload, font-size change).
    pub fn rebuild_all(&mut self, nb: &Notebook) {
        self.blocks = nb.cells.iter().map(|_| CellBlock::empty()).collect();
    }

    /// Terminal resized. Reflow is free, but a *font-size* change (terminal
    /// zoom) invalidates every image's cell dimensions: detect it from the
    /// pixel size the terminal reports (no stdin round-trip) and rebuild.
    pub fn on_resize(&mut self, nb: &Notebook) {
        let Some(picker) = &self.picker else { return };
        let Ok(ws) = crossterm::terminal::window_size() else {
            return;
        };
        if ws.columns == 0 || ws.rows == 0 || ws.width == 0 || ws.height == 0 {
            return; // terminal doesn't report pixels
        }
        let font = ratatui_image::FontSize::new(ws.width / ws.columns, ws.height / ws.rows);
        let cur = picker.font_size();
        if (font.width, font.height) == (cur.width, cur.height) {
            return;
        }
        let ptype = picker.protocol_type();
        #[allow(deprecated)]
        let mut p = Picker::from_fontsize(font);
        p.set_protocol_type(ptype);
        self.picker = Some(p);
        self.rebuild_all(nb);
    }

    /// Graphics protocol + font cell size, for the `D` debug overlay.
    pub fn graphics_summary(&self) -> String {
        match &self.picker {
            Some(p) => {
                let f = p.font_size();
                format!("{:?}, font {}x{} px", p.protocol_type(), f.width, f.height)
            }
            None => "off".into(),
        }
    }

    /// Syntax-highlight source text (used for cached blocks and the live editor).
    /// `lang` may be a name ("rust", "python") or an extension ("rs", "py").
    pub fn highlight(&self, source: &str, lang: &str) -> Vec<Line<'static>> {
        let (syntax, set) = self.syntaxes.find(lang).unwrap_or_else(|| self.syntaxes.plain_text());
        let mut hl = HighlightLines::new(syntax, &self.theme);
        let theme_bg = self.theme.settings.background;
        LinesWithEndings::from(source)
            .map(|line| {
                // a grammar error (a user grammar embedding one its set lacks)
                // leaves the line plain rather than blank
                let Ok(tokens) = hl.highlight_line(line, set) else {
                    return Line::from(show_tabs(line.trim_end_matches('\n'), Style::default()));
                };
                let spans = tokens
                    .into_iter()
                    .flat_map(|(st, txt)| {
                        let (fg, bg) = (st.foreground, st.background);
                        let mut style = Style::default().fg(Color::Rgb(fg.r, fg.g, fg.b));
                        // the terminal's background stands in for the theme's,
                        // but a token's own (invalid code: background-coloured
                        // text on red) must be kept or its text disappears
                        if Some(bg) != theme_bg {
                            style = style.bg(Color::Rgb(bg.r, bg.g, bg.b));
                        }
                        show_tabs(txt.trim_end_matches('\n'), style)
                    })
                    .collect::<Vec<_>>();
                Line::from(spans)
            })
            .collect()
    }

    /// Source lines as `highlight` splits them, uncoloured: a layout pass
    /// wraps these to the same rows.
    pub(super) fn plain(source: &str) -> Vec<Line<'static>> {
        LinesWithEndings::from(source)
            .map(|l| Line::from(show_tabs(l.trim_end_matches('\n'), Style::default())))
            .collect()
    }

    /// Render a cell. `est` is the layout pass: only the row counts of the
    /// result are kept, so it skips highlighting and image decoding (sizes
    /// come from image headers) and guesses rendered math's size.
    pub(super) fn render_cell(&self, cell: &Cell, full_images: bool, est: bool) -> CellBlock {
        let (mut lines, mut images, src_map) = if cell.cell_type == "markdown" {
            self.render_markdown(&cell.source, cell.extra.get("attachments"), est)
        } else if is_latex_raw(cell) {
            // raw cell with metadata.format = text/latex: whole cell is math
            let (mut l, mut im) = (Vec::new(), Vec::new());
            self.push_math(cell.source.trim().trim_matches('$'), &mut l, &mut im, est);
            (l, im, Vec::new())
        } else if est {
            (Self::plain(&cell.source), Vec::new(), Vec::new())
        } else {
            (self.highlight(&cell.source, self.cell_lang(cell)), Vec::new(), Vec::new())
        };
        let src_lines = lines.len();
        for output in cell.outputs.iter().flatten() {
            let data = output.get("data");
            // A kernel that offers text/html means latex and markdown as
            // stand-ins for it (IRkernel sends all of them for `1:3`, the
            // markdown being a numbered list): text/plain reads better here.
            let typeset = data.is_none_or(|d| d.get("text/html").is_none());
            if let Some(img) = self
                .try_image(output, full_images, est)
                .or_else(|| typeset.then(|| self.try_latex(output, est))?)
            {
                self.push_image(img, &mut lines, &mut images);
            } else if let Some(md) = data.and_then(|d| d.get("text/markdown")).filter(|_| typeset) {
                let (md_lines, md_images, _) = self.render_markdown(&join_multiline(md), None, est);
                let base = lines.len();
                lines.extend(md_lines);
                images.extend(
                    md_images.into_iter().map(|im| InlineImage { line: im.line + base, ..im }),
                );
            } else {
                lines.extend(output_lines(output));
            }
        }
        let mut block = CellBlock {
            lines,
            src_lines,
            images,
            src_map,
            out_scroll: usize::MAX,
            collapsed: false,
            full_images,
            rendered: true,
            ..CellBlock::empty()
        };
        block.rewrap(self.width);
        if est {
            block.evict();
        }
        block
    }

    /// Reserve blank lines for `entry` at the current position and record it.
    pub(super) fn push_image(
        &self,
        entry: InlineImage,
        lines: &mut Vec<Line<'static>>,
        images: &mut Vec<InlineImage>,
    ) {
        let entry = InlineImage { line: lines.len(), ..entry };
        for _ in 0..entry.rows {
            lines.push(Line::raw(""));
        }
        images.push(entry);
    }

    /// Wrap a decoded image into a protocol + terminal-cell dimensions.
    /// Whatever its size comes to on screen (see `shown_px`) it is scaled to
    /// once, here, with a real filter; render-time then never rescales (its
    /// default filter is nearest-neighbor, which aliases plot lines badly).
    /// SlicedProtocol transmits once and clips per-row when partially
    /// scrolled off.
    pub(super) fn image_entry(&self, img: image::DynamicImage, full: bool) -> Option<InlineImage> {
        let px = (img.width(), img.height());
        self.image_entry_at(img, px, full)
    }

    /// `image_entry` for an image that asks to be shown at `want` pixels.
    fn image_entry_at(
        &self,
        img: image::DynamicImage,
        want: (u32, u32),
        full: bool,
    ) -> Option<InlineImage> {
        let picker = self.picker.as_ref()?;
        let mut entry = self.sized(want, full)?;
        let (w, h) = entry.px;
        let (from, start) = ((img.width(), img.height()), std::time::Instant::now());
        let img = if (w, h) != (img.width(), img.height()) { resize(img, w, h) } else { img };
        let resized = start.elapsed();
        // kitty: our own id, so the terminal's copy can be deleted on drop
        entry.proto = Some(if picker.protocol_type() == ProtocolType::Kitty {
            use std::sync::atomic::{AtomicU32, Ordering};
            // ids are per kitty window, which under tmux every pane shares:
            // start somewhere of our own, or a second jOtter replaces and
            // deletes this one's images
            static NEXT: std::sync::LazyLock<AtomicU32> = std::sync::LazyLock::new(|| {
                AtomicU32::new(std::process::id().wrapping_mul(0x9E37_79B1))
            });
            let id = NEXT.fetch_add(1, Ordering::Relaxed).max(1);
            let size = ratatui::layout::Size::new(entry.cols, entry.rows);
            let compress = picker.capabilities().contains(&Capability::KittyCompression);
            let tmux = picker.tmux_detected();
            let img = pad_to_cells(img, size, picker.font_size());
            let proto = match kitty_shm(&img, size, id) {
                Some(proto) => proto,
                None => SlicedProtocol::Kitty(Kitty::new(img, size, id, tmux, compress).ok()?),
            };
            entry.kitty = Some(KittyImage { id, tmux });
            KITTY_TRANSMIT.store(true, std::sync::atomic::Ordering::Relaxed);
            proto
        } else {
            SlicedProtocol::new(picker, img, None).ok()?
        });
        // with --log: where an inline animation's frame time goes
        log::debug!(
            "image {from:?} -> {:?}: resize {:.1} ms, encode {:.1} ms",
            (w, h),
            resized.as_secs_f64() * 1e3,
            (start.elapsed() - resized).as_secs_f64() * 1e3
        );
        Some(entry)
    }

    /// Pixel size an image of `px` is shown at: its own, scaled down to the
    /// body width when wider (as JupyterLab does). Then the row cap
    /// (max_image_rows, off by default). `full` skips both. None without
    /// graphics.
    fn shown_px(&self, px: (u32, u32), full: bool) -> Option<(u32, u32)> {
        let font = self.picker.as_ref()?.font_size();
        if full {
            return Some(px);
        }
        // less the gutter: images in a source (markdown) sit right of it
        let max_w = self.width.saturating_sub(GUTTER) as u32 * font.width as u32;
        let max_h = max_image_rows() as u32 * font.height as u32;
        Some(fit_px(px, max_w, max_h))
    }

    /// Layout pass: an image of `want` pixels, sized in cells (as the
    /// protocols round: up) but not encoded.
    pub(super) fn sized(&self, want: (u32, u32), full: bool) -> Option<InlineImage> {
        let font = self.picker.as_ref()?.font_size();
        let (w, h) = self.shown_px(want, full)?;
        Some(InlineImage {
            line: 0,
            col: 0,
            px: (w, h),
            want: (!full).then_some(want),
            cols: (w.div_ceil(font.width.max(1) as u32) as u16).max(1),
            rows: (h.div_ceil(font.height.max(1) as u32) as u16).max(1),
            proto: None,
            kitty: None,
        })
    }

    /// Layout pass: rendered math, guessed at `cols` x `rows` cells.
    pub(super) fn sized_math(&self, cols: usize, rows: u16) -> Option<InlineImage> {
        let font = self.picker.as_ref()?.font_size();
        self.sized(
            (cols.max(1) as u32 * font.width as u32, rows as u32 * font.height as u32),
            false,
        )
    }

    /// Pixel size of an output's raster/SVG image, from its header.
    fn output_image_px(&self, output: &Value) -> Option<(u32, u32)> {
        let data = output.get("data")?;
        for mime in ["image/png", "image/jpeg", "image/gif"] {
            let Some(v) = data.get(mime) else { continue };
            return bytes_px(&b64_bytes(v)?);
        }
        crate::latex::svg_px(&join_multiline(data.get("image/svg+xml")?))
    }

    /// Decode an output's raster/SVG image at its native size.
    fn decode_output_image(&self, output: &Value) -> Option<image::DynamicImage> {
        let data = output.get("data")?;
        for mime in ["image/png", "image/jpeg", "image/gif"] {
            let Some(v) = data.get(mime) else { continue };
            let start = std::time::Instant::now();
            let img = image::load_from_memory(&b64_bytes(v)?).ok()?;
            let decoded = start.elapsed();
            let img = crate::recolor::apply(img);
            log::debug!(
                "image: decode {:.1} ms, recolor {:.1} ms",
                decoded.as_secs_f64() * 1e3,
                (start.elapsed() - decoded).as_secs_f64() * 1e3
            );
            return Some(img);
        }
        let svg = join_multiline(data.get("image/svg+xml")?);
        Some(crate::recolor::apply(image::DynamicImage::ImageRgba8(crate::latex::render_svg(
            &svg,
        )?)))
    }

    /// If the output carries a raster/SVG image and graphics are available,
    /// build a protocol; `full`: every pixel, unfitted (native-size toggle).
    /// Otherwise it is shown at the size its metadata asks for (see
    /// `display_px`), as JupyterLab does, times `image_scale`.
    fn try_image(&self, output: &Value, full: bool, est: bool) -> Option<InlineImage> {
        let s = image_scale(self.picker.as_ref()?.font_size().height);
        let scaled = |(w, h): (u32, u32)| ((w as f32 * s) as u32, (h as f32 * s) as u32);
        let want = |px| if full { px } else { scaled(display_px(output, px)) };
        if est {
            return self.sized(want(self.output_image_px(output)?), full);
        }
        let img = self.decode_output_image(output)?;
        let want = want((img.width(), img.height()));
        self.image_entry_at(img, want, full)
    }

    /// `z`: the cell's first image output, re-decoded at native resolution and
    /// fitted to the screen for a fullscreen overlay. One-off, nothing cached.
    pub fn zoom_image(&self, cell: &Cell, area: Rect) -> Option<SlicedProtocol> {
        let picker = self.picker.as_ref()?;
        let img = cell.outputs.iter().flatten().find_map(|o| self.decode_output_image(o))?;
        let font = picker.font_size();
        let (max_w, max_h) = (
            (area.width as u32 * font.width as u32).max(1),
            (area.height as u32 * font.height as u32).max(1),
        );
        // fits the screen both ways: a small figure is enlarged
        let img = img.resize(max_w, max_h, image::imageops::FilterType::Lanczos3);
        SlicedProtocol::new(picker, img, None).ok()
    }

    /// `Z`: re-render a cell with its output images at native size (or back).
    /// Returns the new state.
    pub fn toggle_full_images(&mut self, idx: usize, cell: &Cell) -> bool {
        let Some(block) = self.blocks.get_mut(idx) else {
            return false;
        };
        block.full_images = !block.full_images;
        let state = block.full_images;
        self.rebuild_cell(idx, cell);
        state
    }

    /// text/latex output (e.g. sympy) -> rendered math image.
    fn try_latex(&self, output: &Value, est: bool) -> Option<InlineImage> {
        let picker = self.picker.as_ref()?;
        let tex = join_multiline(output.get("data")?.get("text/latex")?);
        if est {
            return self.sized_math(1, MATH_ROWS_GUESS.min(crate::config::get().max_math_rows));
        }
        let tex = tex.trim().trim_matches('$').replace("\\displaystyle", "");
        let img = crate::latex::render_math(&tex, picker.font_size().height)?;
        self.image_entry(image::DynamicImage::ImageRgba8(img), false)
    }

    pub(super) fn push_math(
        &self,
        tex: &str,
        lines: &mut Vec<Line<'static>>,
        images: &mut Vec<InlineImage>,
        est: bool,
    ) {
        let rendered = if est {
            self.sized_math(1, MATH_ROWS_GUESS.min(crate::config::get().max_math_rows))
        } else {
            self.picker
                .as_ref()
                .and_then(|p| crate::latex::render_math(tex, p.font_size().height))
                .and_then(|img| self.image_entry(image::DynamicImage::ImageRgba8(img), false))
        };
        match rendered {
            Some(entry) => self.push_image(entry, lines, images),
            None => {
                // no graphics or parse failure: unicode approximation
                for l in crate::latex::to_unicode_approx(tex).lines() {
                    lines.push(Line::styled(
                        format!("    {l}"),
                        Style::new().fg(Color::Magenta).add_modifier(Modifier::ITALIC),
                    ));
                }
            }
        }
    }
}

/// Display math rows a layout pass assumes before rendering (capped by
/// max_math_rows); the real height corrects it once the cell is on screen.
const MATH_ROWS_GUESS: u16 = 2;

/// `px` scaled down, keeping its aspect ratio, to at most `max_w` wide and
/// then `max_h` tall (0: no limit).
pub(super) fn fit_px((mut w, mut h): (u32, u32), max_w: u32, max_h: u32) -> (u32, u32) {
    let scale = |a: u32, to: u32, from: u32| (a as u64 * to as u64 / from as u64).max(1) as u32;
    if max_w > 0 && w > max_w {
        (w, h) = (max_w, scale(h, max_w, w));
    }
    if max_h > 0 && h > max_h {
        (w, h) = (scale(w, max_h, h), max_h);
    }
    (w, h)
}

/// The size an image output of `px` pixels asks to be shown at: `width` and
/// `height` in its metadata (a retina figure asks for half its pixels), a
/// missing one following the aspect ratio.
pub(super) fn display_px(output: &Value, px: (u32, u32)) -> (u32, u32) {
    let meta = ["image/png", "image/jpeg", "image/gif", "image/svg+xml"]
        .iter()
        .find(|m| output["data"].get(**m).is_some())
        .map(|m| &output["metadata"][*m]);
    let get = |k: &str| {
        let v = meta?.get(k)?.as_f64()?;
        (v >= 1.0).then_some(v.min(u32::MAX as f64) as u32)
    };
    let scale =
        |a: u32, to: u32, from: u32| (a as u64 * to as u64 / from.max(1) as u64).max(1) as u32;
    match (get("width"), get("height")) {
        (Some(w), Some(h)) => (w, h),
        (Some(w), None) => (w, scale(px.1, w, px.0)),
        (None, Some(h)) => (scale(px.0, h, px.1), h),
        (None, None) => px,
    }
}

/// Screen pixels per pixel of an image's display size: the `image_scale`
/// config knob, else a terminal row over a JupyterLab code line, so a plot
/// spans as many text rows here as there. Never below 1: shrinking only
/// throws pixels away.
// 17: JupyterLab's default theme (--jp-code-font-size 13px times
// --jp-code-line-height 1.3077); a custom theme there needs image_scale.
pub(super) fn image_scale(font_height: u16) -> f32 {
    match crate::config::get().image_scale {
        s if s > 0.0 => s,
        _ => (font_height as f32 / 17.0).max(1.0),
    }
}

/// `img` at exactly `w` x `h` pixels, Lanczos3, alpha-weighted. SIMD: the
/// image crate's own resize takes 85 ms for a terminal-wide frame, which
/// held an inline animation to a few frames a second.
pub(super) fn resize(img: image::DynamicImage, w: u32, h: u32) -> image::DynamicImage {
    let src = image::DynamicImage::ImageRgba8(img.into_rgba8());
    let mut dst = image::DynamicImage::new_rgba8(w, h);
    match fast_image_resize::Resizer::new().resize(&src, &mut dst, None) {
        Ok(()) => dst,
        Err(_) => src.resize_exact(w, h, image::imageops::FilterType::Lanczos3),
    }
}

/// `img` as kitty image `id` sent through shared memory (see `crate::shm`):
/// its transmit is queued for the next frame, and what comes back only
/// draws the placeholders. None when shared memory is not in use.
pub(super) fn kitty_shm(
    img: &image::DynamicImage,
    size: ratatui::layout::Size,
    id: u32,
) -> Option<SlicedProtocol> {
    if !crate::shm::enabled() {
        return None;
    }
    let rgba = match img.as_rgba8() {
        Some(rgba) => std::borrow::Cow::Borrowed(rgba),
        None => std::borrow::Cow::Owned(img.to_rgba8()),
    };
    let seq = crate::shm::transmit(id, rgba.dimensions(), rgba.as_raw())?;
    queue_kitty_transmit(&seq);
    kitty_placeholders(size, id)
}

/// A kitty image that only draws its placeholders. ratatui-image sends an
/// image's pixels along with its first render, so that render happens
/// here, of a single transparent pixel, into a buffer nobody shows.
pub(super) fn kitty_placeholders(size: ratatui::layout::Size, id: u32) -> Option<SlicedProtocol> {
    use ratatui::widgets::Widget;
    let pixel = image::DynamicImage::new_rgba8(1, 1);
    let proto = SlicedProtocol::Kitty(Kitty::new(pixel, size, id, false, false).ok()?);
    let area = Rect::new(0, 0, 1, 1);
    SlicedImage::new(&proto, SignedPosition { x: 0, y: 0 })
        .render(area, &mut ratatui::buffer::Buffer::empty(area));
    Some(proto)
}

/// `img` centred on a transparent canvas of exactly `size` cells. kitty
/// stretches an image to fill its cells, and those are its size rounded up:
/// unpadded, every image is resampled by a percent or two and its lines blur.
pub(super) fn pad_to_cells(
    img: image::DynamicImage,
    size: ratatui::layout::Size,
    font: ratatui_image::FontSize,
) -> image::DynamicImage {
    let (w, h) = (size.width as u32 * font.width as u32, size.height as u32 * font.height as u32);
    if w <= img.width() && h <= img.height() {
        return img;
    }
    let (w, h) = (w.max(img.width()), h.max(img.height()));
    let img = img.into_rgba8();
    let (x, y) = (((w - img.width()) / 2) as usize, ((h - img.height()) / 2) as usize);
    let mut canvas = image::RgbaImage::new(w, h);
    // whole rows at a time: imageops::overlay blends pixel by pixel, which
    // on a transparent canvas gives the same picture at many times the cost
    let (row, stride) = ((img.width() as usize * 4).max(4), w as usize * 4);
    for (src, dst) in img.chunks_exact(row).zip(canvas.chunks_exact_mut(stride).skip(y)) {
        dst[x * 4..x * 4 + row].copy_from_slice(src);
    }
    image::DynamicImage::ImageRgba8(canvas)
}

/// An output's base64 payload, decoded.
pub(super) fn b64_bytes(v: &Value) -> Option<Vec<u8>> {
    let b64: String = join_multiline(v).split_whitespace().collect();
    base64::engine::general_purpose::STANDARD.decode(b64).ok()
}

/// Pixel size of an encoded raster image, read from its header.
pub(super) fn bytes_px(bytes: &[u8]) -> Option<(u32, u32)> {
    image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .into_dimensions()
        .ok()
}

/// Source text as spans, with each tab shown as a dim `→` (one column, so
/// char columns still map 1:1 onto the editor cursor). ratatui draws a raw
/// `\t` as zero width: a stray tab would be invisible — and in Python, an
/// IndentationError nobody can see.
pub(super) fn show_tabs(text: &str, style: Style) -> Vec<Span<'static>> {
    if !text.contains('\t') {
        return vec![Span::styled(text.to_string(), style)];
    }
    let tab = Style::new().fg(Color::DarkGray);
    let mut out = Vec::new();
    for (i, part) in text.split('\t').enumerate() {
        if i > 0 {
            out.push(Span::styled("→", tab));
        }
        if !part.is_empty() {
            out.push(Span::styled(part.to_string(), style));
        }
    }
    out
}

/// Expand tabs in output text to 8-column stops (terminal semantics),
/// skipping ANSI escape sequences when counting columns.
pub(super) fn expand_tabs(text: &str) -> String {
    if !text.contains('\t') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len() + 16);
    let (mut col, mut in_esc) = (0usize, false);
    for c in text.chars() {
        match c {
            '\t' => {
                let n = 8 - col % 8;
                out.extend(std::iter::repeat_n(' ', n));
                col += n;
            }
            '\n' => {
                out.push(c);
                col = 0;
            }
            '\x1b' => {
                out.push(c);
                in_esc = true;
            }
            _ if in_esc => {
                out.push(c);
                in_esc = !c.is_ascii_alphabetic(); // CSI ends at its final letter
            }
            _ => {
                out.push(c);
                col += c.width().unwrap_or(0);
            }
        }
    }
    out
}

pub(super) fn output_lines(output: &Value) -> Vec<Line<'static>> {
    let (text, style) = match output["output_type"].as_str() {
        Some("stream") => (
            join_multiline(&output["text"]),
            if output["name"] == "stderr" { STDERR_STYLE } else { OUTPUT_STYLE },
        ),
        Some("execute_result") | Some("display_data") => {
            let data = &output["data"];
            let plain = join_multiline(&data["text/plain"]);
            if !plain.is_empty() {
                (plain, OUTPUT_STYLE)
            } else if let Some(obj) = data.as_object() {
                // no renderable rep (or no graphics): name what's there
                (obj.keys().map(|k| format!("[{k}]")).collect::<Vec<_>>().join(" "), OUTPUT_STYLE)
            } else {
                return vec![];
            }
        }
        Some("error") => (
            match &output["traceback"] {
                Value::Array(tb) => {
                    tb.iter().filter_map(|l| l.as_str()).collect::<Vec<_>>().join("\n")
                }
                other => join_multiline(other),
            },
            ERROR_STYLE,
        ),
        _ => return vec![],
    };
    // any remaining \r is a pending-overwrite marker from stream collapsing
    let text = expand_tabs(&text.replace('\r', ""));
    match text.into_text() {
        Ok(t) => t
            .lines
            .into_iter()
            .map(|mut l| {
                if l.spans.iter().all(|s| s.style == Style::default()) {
                    return l.style(style);
                }
                // IPython < 9.14 marks a traceback's error range with only
                // bg:ansiyellow, leaving syntax colours unreadable on it
                for s in &mut l.spans {
                    if matches!(s.style.bg, Some(Color::Yellow | Color::LightYellow)) {
                        s.style.fg = Some(Color::Black);
                    }
                }
                l
            })
            .collect(),
        Err(_) => text.lines().map(|l| Line::styled(l.to_string(), style)).collect(),
    }
}
