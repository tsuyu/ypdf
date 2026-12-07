//! Where a page goes on a sheet of paper, and how its raster is cut up.
//!
//! All of it is arithmetic on device pixels, so it is the same on every
//! platform and is what the tests check. Device pixels are what a printer
//! device context counts in: its origin is the top-left corner of the area the
//! printer can reach, not the corner of the paper.

/// The sheet a printer is printing on, in its own device pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sheet {
    /// Width of the whole sheet of paper.
    pub paper_width: i32,
    /// Height of the whole sheet of paper.
    pub paper_height: i32,
    /// Distance from the paper's left edge to the printable area.
    pub offset_x: i32,
    /// Distance from the paper's top edge to the printable area.
    pub offset_y: i32,
    /// Width of the area the printer can reach.
    pub printable_width: i32,
    /// Height of the area the printer can reach.
    pub printable_height: i32,
    /// Horizontal resolution, pixels per inch.
    pub dpi_x: i32,
    /// Vertical resolution, pixels per inch.
    pub dpi_y: i32,
}

impl Sheet {
    /// A sheet with no unprintable margin. For tests and virtual printers.
    #[must_use]
    pub const fn borderless(width: i32, height: i32, dpi: i32) -> Self {
        Self {
            paper_width: width,
            paper_height: height,
            offset_x: 0,
            offset_y: 0,
            printable_width: width,
            printable_height: height,
            dpi_x: dpi,
            dpi_y: dpi,
        }
    }

    /// True when nothing can be laid out on it.
    #[must_use]
    pub const fn is_unusable(&self) -> bool {
        self.printable_width <= 0
            || self.printable_height <= 0
            || self.dpi_x <= 0
            || self.dpi_y <= 0
    }
}

/// How a page is sized on the sheet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Scaling {
    /// As large as the printable area allows, keeping the aspect ratio.
    #[default]
    Fit,
    /// At its true size, shrunk only if it would not otherwise fit. Small
    /// pages are never enlarged.
    ActualSize,
}

/// Where one page lands on the sheet, in device pixels from the top-left of
/// the printable area.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placement {
    /// Left edge.
    pub x: i32,
    /// Top edge.
    pub y: i32,
    /// Width.
    pub width: i32,
    /// Height.
    pub height: i32,
    /// Quarter turns clockwise applied so the page matches the paper.
    pub quarter_turns: u8,
}

/// Lay a page of `page_pt` points out on `sheet`.
///
/// The page is centred on the *paper*, not on the printable area, because a
/// printer's margins are rarely even and a page centred between them looks
/// crooked. It is then nudged back inside the printable area if centring put
/// it partly outside.
///
/// With `auto_rotate`, a landscape page on portrait paper (or the reverse) is
/// turned a quarter clockwise so it fills the sheet instead of shrinking to a
/// strip across the middle.
///
/// Returns `None` for a page with no usable size, or a sheet with nothing
/// printable on it.
#[must_use]
pub fn place(
    page_pt: (f32, f32),
    sheet: &Sheet,
    scaling: Scaling,
    auto_rotate: bool,
) -> Option<Placement> {
    let (width_pt, height_pt) = (f64::from(page_pt.0), f64::from(page_pt.1));
    let usable = |v: f64| v.is_finite() && v > 0.0;
    if !usable(width_pt) || !usable(height_pt) || sheet.is_unusable() {
        return None;
    }

    let page_landscape = width_pt > height_pt;
    let sheet_landscape = sheet.printable_width > sheet.printable_height;
    let square = (width_pt - height_pt).abs() < f64::EPSILON
        || sheet.printable_width == sheet.printable_height;
    let turn = auto_rotate && !square && page_landscape != sheet_landscape;
    let (width_pt, height_pt) = if turn {
        (height_pt, width_pt)
    } else {
        (width_pt, height_pt)
    };

    let printable_w = f64::from(sheet.printable_width);
    let printable_h = f64::from(sheet.printable_height);
    let natural_w = width_pt * f64::from(sheet.dpi_x) / 72.0;
    let natural_h = height_pt * f64::from(sheet.dpi_y) / 72.0;

    let fit = (printable_w / natural_w).min(printable_h / natural_h);
    let factor = match scaling {
        Scaling::Fit => fit,
        Scaling::ActualSize => fit.min(1.0),
    };

    let width = to_pixels(natural_w * factor).clamp(1, sheet.printable_width);
    let height = to_pixels(natural_h * factor).clamp(1, sheet.printable_height);

    let x =
        ((sheet.paper_width - width) / 2 - sheet.offset_x).clamp(0, sheet.printable_width - width);
    let y = ((sheet.paper_height - height) / 2 - sheet.offset_y)
        .clamp(0, sheet.printable_height - height);

    Some(Placement {
        x,
        y,
        width,
        height,
        quarter_turns: u8::from(turn),
    })
}

/// The size to render a placed page at.
///
/// Normally the placement's own size — one raster pixel per printer dot. A
/// printer finer than `max_dpi` gets a coarser raster that it stretches to
/// fit: past about 600 dpi the extra detail is invisible on paper but the
/// rendering cost keeps growing with the square of the resolution.
#[must_use]
pub fn raster_size(placement: &Placement, sheet: &Sheet, max_dpi: u32) -> (u32, u32) {
    let width = u32::try_from(placement.width.max(1)).unwrap_or(1);
    let height = u32::try_from(placement.height.max(1)).unwrap_or(1);
    let dpi = u32::try_from(sheet.dpi_x.max(sheet.dpi_y)).unwrap_or(0);
    if max_dpi == 0 || dpi <= max_dpi {
        return (width, height);
    }

    let factor = f64::from(max_dpi) / f64::from(dpi);
    let scale = |v: u32| u32::try_from(to_pixels(f64::from(v) * factor).max(1)).unwrap_or(1);
    (scale(width), scale(height))
}

/// Cut a raster `width` pixels wide and `height` tall into strips of at most
/// `budget_bytes` each, top to bottom, as `(first row, rows)`.
///
/// Every strip is at least one row, however narrow the budget.
#[must_use]
pub fn bands(width: u32, height: u32, budget_bytes: u64) -> Vec<(u32, u32)> {
    if width == 0 || height == 0 {
        return Vec::new();
    }
    let row_bytes = u64::from(width) * 4;
    let rows = u32::try_from((budget_bytes / row_bytes).max(1))
        .unwrap_or(u32::MAX)
        .min(height);

    let mut out = Vec::new();
    let mut top = 0;
    while top < height {
        let take = rows.min(height - top);
        out.push((top, take));
        top += take;
    }
    out
}

/// Where rows `top..top + rows` of a `raster_height` raster land on paper,
/// when the whole raster is stretched over `dest_height` pixels from `dest_y`.
///
/// Returns `(y, height)`. The ends are computed from the raster rows rather
/// than by adding up strip heights, so consecutive strips meet exactly: no
/// gap and no overlap however the rounding falls.
#[must_use]
pub fn dest_span(
    top: u32,
    rows: u32,
    raster_height: u32,
    dest_y: i32,
    dest_height: i32,
) -> (i32, i32) {
    if raster_height == 0 {
        return (dest_y, 0);
    }
    let edge = |row: u32| {
        let offset = i64::from(row) * i64::from(dest_height) / i64::from(raster_height);
        i64::from(dest_y) + offset
    };
    let start = edge(top);
    let end = edge(top.saturating_add(rows).min(raster_height));
    (
        i32::try_from(start).unwrap_or(dest_y),
        i32::try_from(end - start).unwrap_or(0),
    )
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "clamped to the i32 range first"
)]
fn to_pixels(value: f64) -> i32 {
    value.round().clamp(0.0, f64::from(i32::MAX)) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    /// US Letter at 600 dpi with a quarter-inch margin all round.
    const LETTER_600: Sheet = Sheet {
        paper_width: 5100,
        paper_height: 6600,
        offset_x: 150,
        offset_y: 150,
        printable_width: 4800,
        printable_height: 6300,
        dpi_x: 600,
        dpi_y: 600,
    };

    #[test]
    fn a_letter_page_fills_the_printable_width() {
        let p = place((612.0, 792.0), &LETTER_600, Scaling::Fit, true).unwrap();
        // 4800 / 5100 is tighter than 6300 / 6600, so width decides.
        assert_eq!(p.width, 4800);
        assert_eq!(p.height, 6212);
        assert_eq!(p.quarter_turns, 0);
        // Centred: the space above and below is equal to within a pixel.
        let above = p.y;
        let below = LETTER_600.printable_height - p.y - p.height;
        assert!((above - below).abs() <= 1, "{above} vs {below}");
    }

    #[test]
    fn the_aspect_ratio_survives_fitting() {
        let p = place((612.0, 792.0), &LETTER_600, Scaling::Fit, false).unwrap();
        let ratio = f64::from(p.width) / f64::from(p.height);
        assert!((ratio - 612.0 / 792.0).abs() < 0.001, "{ratio}");
    }

    #[test]
    fn a_landscape_page_is_turned_to_match_portrait_paper() {
        let p = place((792.0, 612.0), &LETTER_600, Scaling::Fit, true).unwrap();
        assert_eq!(p.quarter_turns, 1);
        assert!(p.height > p.width, "laid out portrait after the turn");
    }

    #[test]
    fn without_auto_rotate_a_landscape_page_shrinks_instead() {
        let p = place((792.0, 612.0), &LETTER_600, Scaling::Fit, false).unwrap();
        assert_eq!(p.quarter_turns, 0);
        assert_eq!(p.width, 4800);
        assert!(p.height < 4800);
    }

    #[test]
    fn a_square_page_is_never_turned() {
        let p = place((500.0, 500.0), &LETTER_600, Scaling::Fit, true).unwrap();
        assert_eq!(p.quarter_turns, 0);
    }

    #[test]
    fn actual_size_keeps_a_small_page_small() {
        // A6 is 297.6 × 419.5 pt: 2480 × 3496 pixels at 600 dpi.
        let p = place((297.6, 419.5), &LETTER_600, Scaling::ActualSize, true).unwrap();
        assert_eq!((p.width, p.height), (2480, 3496));
    }

    #[test]
    fn actual_size_still_shrinks_a_page_too_big_for_the_sheet() {
        // A3 on Letter.
        let p = place((842.0, 1191.0), &LETTER_600, Scaling::ActualSize, true).unwrap();
        assert!(p.width <= 4800 && p.height <= 6300);
        assert_eq!(p.height, 6300);
    }

    #[test]
    fn the_page_is_centred_on_the_paper_not_the_printable_area() {
        // A printer with a deep bottom margin: printable area is shifted up.
        let sheet = Sheet {
            offset_y: 100,
            printable_height: 6000, // 500 px lost at the bottom
            ..LETTER_600
        };
        let p = place((297.6, 419.5), &sheet, Scaling::ActualSize, true).unwrap();
        let top_on_paper = p.y + sheet.offset_y;
        let bottom_on_paper = sheet.paper_height - (top_on_paper + p.height);
        assert!((top_on_paper - bottom_on_paper).abs() <= 1);
    }

    #[test]
    fn centring_never_pushes_the_page_out_of_reach() {
        let sheet = Sheet {
            offset_y: 600,
            printable_height: 5900,
            ..LETTER_600
        };
        let p = place((612.0, 792.0), &sheet, Scaling::Fit, true).unwrap();
        assert!(p.y >= 0);
        assert!(p.y + p.height <= sheet.printable_height);
    }

    #[test]
    fn unusable_input_places_nothing() {
        assert!(place((0.0, 792.0), &LETTER_600, Scaling::Fit, true).is_none());
        assert!(place((f32::NAN, 792.0), &LETTER_600, Scaling::Fit, true).is_none());
        let blank = Sheet::borderless(0, 0, 600);
        assert!(place((612.0, 792.0), &blank, Scaling::Fit, true).is_none());
    }

    #[test]
    fn the_raster_matches_the_placement_up_to_the_cap() {
        let p = place((612.0, 792.0), &LETTER_600, Scaling::Fit, true).unwrap();
        let size = raster_size(&p, &LETTER_600, 600);
        assert_eq!(size, (p.width.unsigned_abs(), p.height.unsigned_abs()));
    }

    #[test]
    fn a_fine_printer_gets_a_capped_raster() {
        let sheet = Sheet::borderless(10_200, 13_200, 1200);
        let p = place((612.0, 792.0), &sheet, Scaling::Fit, true).unwrap();
        let (w, h) = raster_size(&p, &sheet, 600);
        assert_eq!((w, h), (5100, 6600));
    }

    #[test]
    fn bands_cover_every_row_exactly_once() {
        let strips = bands(5000, 6601, 5000 * 4 * 512);
        assert_eq!(strips.first(), Some(&(0, 512)));
        let mut next = 0;
        for (top, rows) in &strips {
            assert_eq!(*top, next);
            assert!(*rows > 0);
            next += rows;
        }
        assert_eq!(next, 6601);
    }

    #[test]
    fn a_tiny_budget_still_makes_progress() {
        assert_eq!(bands(10_000, 3, 1), vec![(0, 1), (1, 1), (2, 1)]);
        assert!(bands(0, 10, 1024).is_empty());
    }

    #[test]
    fn stretched_strips_meet_without_gaps() {
        let raster_h = 3300;
        let (dest_y, dest_h) = (75, 6600);
        let mut expected_y = dest_y;
        for (top, rows) in bands(2550, raster_h, 2550 * 4 * 97) {
            let (y, h) = dest_span(top, rows, raster_h, dest_y, dest_h);
            assert_eq!(y, expected_y, "strip at row {top}");
            expected_y = y + h;
        }
        assert_eq!(expected_y, dest_y + dest_h);
    }
}
