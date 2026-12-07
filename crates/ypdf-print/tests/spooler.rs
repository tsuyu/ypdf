// Integration tests compile as their own crate, so `cfg(test)` is not set and
// the clippy.toml allowance for tests does not reach here. A panic is the
// failure report in a test.
#![allow(clippy::expect_used, clippy::unwrap_used)]
#![cfg(windows)]

//! A real job through the real spooler.
//!
//! Ignored by default: it needs the "Microsoft Print to PDF" printer, which
//! Windows ships but an administrator can remove, and the vendored PDFium.
//! Run it with `cargo test -p ypdf-print --test spooler -- --ignored`.
//!
//! The printer writes its output to a file, so the test prints a real document
//! end to end — PDFium strips, GDI, the spooler, a driver — without paper, and
//! then checks the file the driver wrote.

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use ypdf_core::Result;
use ypdf_print::{JobOptions, Outcome, PageToPrint, Printer, StripSource};
use ypdf_render::{BandRenderer, BandRequest, DocumentId, QuarterTurns, RenderEvent, RenderHandle};

const PRINTER: &str = "Microsoft Print to PDF";

struct Strips {
    renderer: BandRenderer,
    doc: DocumentId,
}

impl StripSource for Strips {
    fn strip(
        &self,
        page: u32,
        size: (u32, u32),
        quarter_turns: u8,
        top: u32,
        rows: u32,
    ) -> Result<Vec<u8>> {
        self.renderer
            .render(BandRequest {
                doc: self.doc,
                page: i32::try_from(page).unwrap(),
                width: size.0,
                height: size.1,
                rotation: QuarterTurns(quarter_turns),
                top,
                rows,
            })
            .map(|band| band.bgrx)
    }
}

#[test]
#[ignore = "needs the Microsoft Print to PDF printer"]
fn prints_a_document_to_microsoft_print_to_pdf() {
    let fixture =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/two-pages.pdf");
    let output = std::env::temp_dir().join("ypdf-print-smoke.pdf");
    let _ = std::fs::remove_file(&output);

    let render = RenderHandle::spawn().unwrap_or_else(|e| panic!("{}", e.report().to_human()));
    let doc = render.open(fixture, None);
    let info = loop {
        match render.recv_event().expect("render thread alive") {
            RenderEvent::Opened { doc: d, info } if d == doc => break info,
            RenderEvent::Failed { error, .. } => panic!("{}", error.report().to_human()),
            _ => {}
        }
    };

    let pages: Vec<PageToPrint> = info
        .page_sizes_pt
        .iter()
        .enumerate()
        .map(|(index, &size_pt)| PageToPrint {
            index: u32::try_from(index).unwrap(),
            size_pt,
        })
        .collect();
    let source = Strips {
        renderer: render.band_renderer(),
        doc,
    };

    // When it is the default printer, take it with the settings the print
    // dialog hands back, so the job runs on exactly what a user's choice
    // produces. Never the default otherwise: that could be real paper.
    let printer = Printer::default_printer()
        .ok()
        .flatten()
        .filter(|p| p.name() == PRINTER)
        .unwrap_or_else(|| Printer::named(PRINTER));
    eprintln!("dialog settings: {:?}", printer.settings_size());
    let mut device = printer
        .open()
        .unwrap_or_else(|e| panic!("{}", e.report().to_human()))
        .with_output(output.clone());
    let mut progress = Vec::new();
    let outcome = ypdf_print::run(
        &mut device,
        &source,
        &pages,
        &JobOptions::new("yPDF smoke test"),
        &AtomicBool::new(false),
        &mut |n| progress.push(n),
    )
    .unwrap_or_else(|e| panic!("{}", e.report().to_human()));
    drop(device);

    assert_eq!(
        outcome,
        Outcome::Printed {
            pages: 2,
            skipped: vec![]
        }
    );
    assert_eq!(progress, vec![1, 2]);

    // The spooler hands the job to the driver after EndDoc returns; the file
    // appears a moment later.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let bytes = loop {
        // Finished once the end-of-file marker is in the last few bytes.
        if let Ok(bytes) = std::fs::read(&output)
            && bytes[bytes.len().saturating_sub(16)..]
                .windows(5)
                .any(|w| w == b"%%EOF")
        {
            break bytes;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the printer never wrote {}",
            output.display()
        );
        std::thread::sleep(Duration::from_millis(200));
    };
    assert!(bytes.starts_with(b"%PDF-"), "not a PDF");
    // Two sheets, each carrying a page-sized image: well past a blank file.
    assert!(
        bytes.len() > 20_000,
        "suspiciously small: {} bytes",
        bytes.len()
    );
    eprintln!("printed {} bytes to {}", bytes.len(), output.display());
}

/// The path every real print takes: settings read out of the print dialog's
/// memory blocks, then a device context opened with them.
///
/// Uses the default printer without showing the dialog, and never starts a
/// job — the default printer may be a real one, and opening a device context
/// on it costs no paper.
#[test]
#[ignore = "needs a default printer"]
fn the_default_printers_settings_open_a_usable_device() {
    use ypdf_print::Device;

    let printer = Printer::default_printer()
        .unwrap_or_else(|e| panic!("{}", e.report().to_human()))
        .expect("a default printer");
    assert!(!printer.name().is_empty());

    // DEVMODEW alone is 220 bytes; drivers append their own data after it.
    let size = printer
        .settings_size()
        .expect("the dialog returned settings");
    assert!(size >= 200, "settings of {size} bytes");

    let device = printer
        .open()
        .unwrap_or_else(|e| panic!("{}", e.report().to_human()));
    let sheet = device.sheet();
    assert!(!sheet.is_unusable(), "{sheet:?}");
    assert!(sheet.printable_width <= sheet.paper_width);
    eprintln!("{}: {size} bytes of settings, {sheet:?}", printer.name());
}
