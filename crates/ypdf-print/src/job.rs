//! Walking a print job through a device.
//!
//! The loop is generic over where pixels come from ([`StripSource`]) and where
//! they go ([`Device`]), so it can be tested with neither a printer nor PDFium.

use std::sync::atomic::{AtomicBool, Ordering};

use ypdf_core::{Error, Result};

use crate::layout::{Scaling, Sheet, bands, dest_span, place, raster_size};

/// Somewhere pages can be printed: a printer, in practice.
pub trait Device {
    /// The sheet being printed on.
    fn sheet(&self) -> Sheet;
    /// Begin the job. `title` is what the print queue shows.
    fn start_doc(&mut self, title: &str) -> Result<()>;
    /// Begin a sheet.
    fn start_page(&mut self) -> Result<()>;
    /// Draw a strip of `width × rows` BGRx pixels, stretched over the
    /// rectangle `x, y, dest_width, dest_height` of the printable area.
    fn draw(
        &mut self,
        dest: (i32, i32, i32, i32),
        width: u32,
        rows: u32,
        bgrx: &[u8],
    ) -> Result<()>;
    /// Finish a sheet.
    fn end_page(&mut self) -> Result<()>;
    /// Finish the job and hand it to the printer.
    fn end_doc(&mut self) -> Result<()>;
    /// Throw the job away. Must be safe to call at any point.
    fn abort(&mut self);
}

/// Where page pixels come from.
pub trait StripSource {
    /// Rows `top..top + rows` of page `page` (0-based) rendered at
    /// `width × height`, turned `quarter_turns` clockwise, as tightly packed
    /// BGRx.
    fn strip(
        &self,
        page: u32,
        size: (u32, u32),
        quarter_turns: u8,
        top: u32,
        rows: u32,
    ) -> Result<Vec<u8>>;
}

/// One page of the job.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PageToPrint {
    /// 0-based page index in the document.
    pub index: u32,
    /// Its size in points, as displayed (the page's own rotation applied).
    pub size_pt: (f32, f32),
}

/// How the job is laid out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobOptions {
    /// What the print queue calls the job.
    pub title: String,
    /// How each page is sized on the sheet.
    pub scaling: Scaling,
    /// Turn pages to match the paper's orientation.
    pub auto_rotate: bool,
    /// Finest raster sent to the printer, in dots per inch.
    pub max_dpi: u32,
    /// Largest strip held in memory at once, in bytes.
    pub band_bytes: u64,
}

impl JobOptions {
    /// Finest raster for a normal job.
    pub const FULL_DPI: u32 = 600;
    /// Finest raster when the document only permits low-quality printing.
    pub const LOW_QUALITY_DPI: u32 = 150;
    /// Default strip budget: 16 MB, about 800 rows of a 600 dpi Letter page.
    pub const BAND_BYTES: u64 = 16 * 1024 * 1024;

    /// Defaults for a job called `title`.
    #[must_use]
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            scaling: Scaling::Fit,
            auto_rotate: true,
            max_dpi: Self::FULL_DPI,
            band_bytes: Self::BAND_BYTES,
        }
    }
}

/// How a job ended, when it did not fail.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Sent to the printer.
    Printed {
        /// Sheets printed.
        pages: usize,
        /// 1-based numbers of pages left out because they have no size.
        skipped: Vec<u32>,
    },
    /// Stopped by the user; nothing was printed.
    Cancelled,
}

/// Print `pages` on `device`, pulling pixels from `source`.
///
/// Checks `cancel` before every strip, so stopping is quick even on a page
/// that takes seconds to render. `progress` is told how many pages are done
/// after each one.
///
/// Every way out other than success aborts the job, so a half-printed
/// document is never sent to the printer.
pub fn run<D: Device + ?Sized, S: StripSource + ?Sized>(
    device: &mut D,
    source: &S,
    pages: &[PageToPrint],
    options: &JobOptions,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(usize),
) -> Result<Outcome> {
    let sheet = device.sheet();
    if sheet.is_unusable() {
        return Err(Error::Backend {
            backend: "printer",
            detail: format!(
                "The printer reports a printable area of {}×{} pixels at {}×{} dpi.",
                sheet.printable_width, sheet.printable_height, sheet.dpi_x, sheet.dpi_y
            ),
        });
    }

    device.start_doc(&options.title)?;
    match print_pages(device, source, pages, options, &sheet, cancel, progress) {
        Ok(Outcome::Printed { pages: 0, skipped }) => {
            // Nothing drawable: an empty job would only feed a blank sheet.
            device.abort();
            Ok(Outcome::Printed { pages: 0, skipped })
        }
        Ok(Outcome::Printed { pages, skipped }) => {
            if let Err(e) = device.end_doc() {
                device.abort();
                return Err(e);
            }
            Ok(Outcome::Printed { pages, skipped })
        }
        Ok(Outcome::Cancelled) => {
            device.abort();
            Ok(Outcome::Cancelled)
        }
        Err(e) => {
            device.abort();
            Err(e)
        }
    }
}

fn print_pages<D: Device + ?Sized, S: StripSource + ?Sized>(
    device: &mut D,
    source: &S,
    pages: &[PageToPrint],
    options: &JobOptions,
    sheet: &Sheet,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(usize),
) -> Result<Outcome> {
    let mut printed = 0;
    let mut skipped = Vec::new();

    for (done, page) in pages.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Ok(Outcome::Cancelled);
        }

        let Some(placement) = place(page.size_pt, sheet, options.scaling, options.auto_rotate)
        else {
            skipped.push(page.index.saturating_add(1));
            progress(done + 1);
            continue;
        };
        let (width, height) = raster_size(&placement, sheet, options.max_dpi);

        device.start_page()?;
        for (top, rows) in bands(width, height, options.band_bytes) {
            if cancel.load(Ordering::Relaxed) {
                return Ok(Outcome::Cancelled);
            }
            let bgrx = source.strip(
                page.index,
                (width, height),
                placement.quarter_turns,
                top,
                rows,
            )?;
            let (y, dest_height) = dest_span(top, rows, height, placement.y, placement.height);
            if dest_height > 0 {
                device.draw(
                    (placement.x, y, placement.width, dest_height),
                    width,
                    rows,
                    &bgrx,
                )?;
            }
        }
        device.end_page()?;

        printed += 1;
        progress(done + 1);
    }

    Ok(Outcome::Printed {
        pages: printed,
        skipped,
    })
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::*;

    #[derive(Debug, Default)]
    struct Recorder {
        calls: Vec<String>,
        fail_end_page: bool,
    }

    impl Device for Recorder {
        fn sheet(&self) -> Sheet {
            Sheet::borderless(850, 1100, 100)
        }
        fn start_doc(&mut self, title: &str) -> Result<()> {
            self.calls.push(format!("start_doc {title}"));
            Ok(())
        }
        fn start_page(&mut self) -> Result<()> {
            self.calls.push("start_page".into());
            Ok(())
        }
        fn draw(
            &mut self,
            dest: (i32, i32, i32, i32),
            width: u32,
            rows: u32,
            bgrx: &[u8],
        ) -> Result<()> {
            assert_eq!(bgrx.len() as u64, u64::from(width) * u64::from(rows) * 4);
            self.calls.push(format!("draw {dest:?}"));
            Ok(())
        }
        fn end_page(&mut self) -> Result<()> {
            if self.fail_end_page {
                return Err(Error::Backend {
                    backend: "printer",
                    detail: "out of paper".into(),
                });
            }
            self.calls.push("end_page".into());
            Ok(())
        }
        fn end_doc(&mut self) -> Result<()> {
            self.calls.push("end_doc".into());
            Ok(())
        }
        fn abort(&mut self) {
            self.calls.push("abort".into());
        }
    }

    /// One `strip` call: page, raster size, quarter turns, top, rows.
    type Asked = (u32, (u32, u32), u8, u32, u32);

    /// Hands back white strips and remembers what it was asked for.
    #[derive(Default)]
    struct White {
        asked: RefCell<Vec<Asked>>,
        cancel_after: Cell<Option<usize>>,
        flag: Option<&'static AtomicBool>,
    }

    impl StripSource for White {
        fn strip(
            &self,
            page: u32,
            size: (u32, u32),
            turns: u8,
            top: u32,
            rows: u32,
        ) -> Result<Vec<u8>> {
            self.asked.borrow_mut().push((page, size, turns, top, rows));
            if let (Some(n), Some(flag)) = (self.cancel_after.get(), self.flag)
                && self.asked.borrow().len() >= n
            {
                flag.store(true, Ordering::Relaxed);
            }
            Ok(vec![0xFF; (size.0 * rows * 4) as usize])
        }
    }

    fn letter(index: u32) -> PageToPrint {
        PageToPrint {
            index,
            size_pt: (612.0, 792.0),
        }
    }

    fn options() -> JobOptions {
        JobOptions {
            // Small strips so one page takes several.
            band_bytes: 850 * 4 * 300,
            ..JobOptions::new("report.pdf")
        }
    }

    #[test]
    fn a_job_prints_every_page_in_strips_and_finishes() {
        let mut device = Recorder::default();
        let source = White::default();
        let mut seen = Vec::new();
        let outcome = run(
            &mut device,
            &source,
            &[letter(0), letter(4)],
            &options(),
            &AtomicBool::new(false),
            &mut |n| seen.push(n),
        )
        .unwrap();

        assert_eq!(
            outcome,
            Outcome::Printed {
                pages: 2,
                skipped: vec![]
            }
        );
        assert_eq!(seen, vec![1, 2]);
        assert_eq!(device.calls.first().unwrap(), "start_doc report.pdf");
        assert_eq!(device.calls.last().unwrap(), "end_doc");
        assert_eq!(
            device.calls.iter().filter(|c| *c == "start_page").count(),
            2
        );
        assert!(!device.calls.contains(&"abort".to_string()));

        let asked = source.asked.borrow();
        assert!(asked.len() > 2, "each page was cut into several strips");
        assert!(asked.iter().any(|a| a.0 == 4), "page indices pass through");
        // At 100 dpi a Letter page is 850 × 1100: the whole borderless sheet.
        assert_eq!(asked[0].1, (850, 1100));
    }

    #[test]
    fn a_page_with_no_size_is_skipped_and_reported() {
        let mut device = Recorder::default();
        let pages = [
            letter(0),
            PageToPrint {
                index: 1,
                size_pt: (0.0, 0.0),
            },
        ];
        let outcome = run(
            &mut device,
            &White::default(),
            &pages,
            &options(),
            &AtomicBool::new(false),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(
            outcome,
            Outcome::Printed {
                pages: 1,
                skipped: vec![2]
            }
        );
        assert_eq!(
            device.calls.iter().filter(|c| *c == "start_page").count(),
            1
        );
    }

    #[test]
    fn nothing_printable_aborts_instead_of_feeding_a_blank_sheet() {
        let mut device = Recorder::default();
        let pages = [PageToPrint {
            index: 0,
            size_pt: (0.0, 10.0),
        }];
        let outcome = run(
            &mut device,
            &White::default(),
            &pages,
            &options(),
            &AtomicBool::new(false),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(
            outcome,
            Outcome::Printed {
                pages: 0,
                skipped: vec![1]
            }
        );
        assert_eq!(device.calls.last().unwrap(), "abort");
        assert!(!device.calls.contains(&"end_doc".to_string()));
    }

    #[test]
    fn cancelling_mid_page_aborts_the_job() {
        static CANCEL: AtomicBool = AtomicBool::new(false);
        let mut device = Recorder::default();
        let source = White {
            flag: Some(&CANCEL),
            ..White::default()
        };
        source.cancel_after.set(Some(2));

        let outcome = run(
            &mut device,
            &source,
            &[letter(0), letter(1)],
            &options(),
            &CANCEL,
            &mut |_| {},
        )
        .unwrap();

        assert_eq!(outcome, Outcome::Cancelled);
        assert_eq!(source.asked.borrow().len(), 2, "stopped at the next strip");
        assert_eq!(device.calls.last().unwrap(), "abort");
        assert!(!device.calls.contains(&"end_doc".to_string()));
    }

    #[test]
    fn a_device_failure_aborts_and_is_reported() {
        let mut device = Recorder {
            fail_end_page: true,
            ..Recorder::default()
        };
        let error = run(
            &mut device,
            &White::default(),
            &[letter(0)],
            &options(),
            &AtomicBool::new(false),
            &mut |_| {},
        )
        .unwrap_err();
        assert_eq!(error.code(), "E_BACKEND");
        assert_eq!(device.calls.last().unwrap(), "abort");
    }

    #[test]
    fn an_empty_printable_area_fails_before_the_job_starts() {
        struct Blank;
        impl Device for Blank {
            fn sheet(&self) -> Sheet {
                Sheet::borderless(0, 0, 0)
            }
            fn start_doc(&mut self, _: &str) -> Result<()> {
                panic!("must not start");
            }
            fn start_page(&mut self) -> Result<()> {
                Ok(())
            }
            fn draw(&mut self, _: (i32, i32, i32, i32), _: u32, _: u32, _: &[u8]) -> Result<()> {
                Ok(())
            }
            fn end_page(&mut self) -> Result<()> {
                Ok(())
            }
            fn end_doc(&mut self) -> Result<()> {
                Ok(())
            }
            fn abort(&mut self) {}
        }
        let result = run(
            &mut Blank,
            &White::default(),
            &[letter(0)],
            &options(),
            &AtomicBool::new(false),
            &mut |_| {},
        );
        assert!(result.is_err());
    }
}
