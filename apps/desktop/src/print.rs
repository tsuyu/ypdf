//! The print panel (spec §2.1, "Print PDF").
//!
//! yPDF chooses *what* to print — which pages, how they sit on the paper — and
//! the standard Windows print dialog chooses *where*: the printer, its
//! properties, the number of copies. Splitting it this way keeps the page range
//! in the same syntax as everywhere else in yPDF, and keeps everything the
//! printer driver knows about (paper trays, duplex, colour) in the driver's own
//! dialog.
//!
//! The job runs on its own thread. It pulls each page from the render thread a
//! strip at a time, behind whatever the viewer is waiting for, so a long job
//! never freezes the window. What prints is the document as the viewer holds
//! it — unsaved edits included — because that is what the user is looking at.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::JoinHandle;

use crossbeam_channel::{Receiver, bounded};
use egui::{Context, Ui};
use ypdf_core::{Error, Result};
use ypdf_doc::{PageSpec, Pdf};
use ypdf_print::{JobOptions, Outcome, PageToPrint, Printer, Scaling, StripSource};
use ypdf_render::{
    BandRenderer, BandRequest, DocumentId, PageIndex, PrintPermission, QuarterTurns,
};

/// Which pages to print.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Range {
    /// The whole document.
    #[default]
    All,
    /// The page in view.
    Current,
    /// The pages selected in the thumbnail sidebar.
    Selected,
    /// A page expression such as `1-3, 7, 10-`.
    Custom,
}

/// What the panel needs to know about the document it would print.
#[derive(Debug)]
pub struct Target<'a> {
    /// Which document.
    pub doc: DocumentId,
    /// Pages in the document.
    pub page_count: PageIndex,
    /// The page in view, 0-based.
    pub current_page: PageIndex,
    /// Pages selected in the sidebar, 0-based.
    pub selected: &'a BTreeSet<PageIndex>,
    /// What the document's permissions say about printing; `None` until
    /// known, in which case they are read from the file when Print is pressed.
    pub permission: Option<PrintPermission>,
    /// True when the viewer holds changes that are not saved.
    pub unsaved: bool,
}

/// What the panel is asking the application to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Choose a printer and start the job.
    Print,
}

/// State of the print panel and of the job it started, if any.
#[derive(Debug)]
pub struct PrintPanel {
    /// Is it showing?
    pub open: bool,
    range: Range,
    custom: String,
    scaling: Scaling,
    auto_rotate: bool,
    /// The document the user has said to print although its author did not
    /// permit it. One document, one job: the confirmation is about that file,
    /// and must not carry over to the next one opened.
    override_denied: Option<DocumentId>,
    /// Why the last attempt failed.
    error: Option<String>,
    /// How the last job ended, when it did not fail.
    finished: Option<String>,
    job: Option<Job>,
}

impl Default for PrintPanel {
    fn default() -> Self {
        Self {
            open: false,
            range: Range::All,
            custom: String::new(),
            scaling: Scaling::Fit,
            auto_rotate: true,
            override_denied: None,
            error: None,
            finished: None,
            job: None,
        }
    }
}

/// A job on its way to the printer.
#[derive(Debug)]
struct Job {
    doc: DocumentId,
    printer: String,
    total: usize,
    done: Arc<AtomicUsize>,
    cancel: Arc<AtomicBool>,
    /// The document was replaced by an edit while this job was printing.
    document_changed: bool,
    result: Receiver<Result<Outcome>>,
    thread: Option<JoinHandle<()>>,
}

impl PrintPanel {
    /// Open the panel, clearing what the previous attempt left behind.
    pub fn show_panel(&mut self) {
        self.open = true;
        if self.job.is_none() {
            self.error = None;
            self.finished = None;
        }
    }

    /// True while a job is running.
    #[must_use]
    pub const fn is_printing(&self) -> bool {
        self.job.is_some()
    }

    /// Record a failure to report in the panel.
    pub fn fail(&mut self, error: &Error) {
        tracing::warn!("print: {}", error.report().to_human());
        self.error = Some(error.message());
    }

    /// Note that `doc` was replaced by an edited copy. A job printing from it
    /// is stopped: the rest of its pages would come from a different document.
    pub fn document_changed(&mut self, doc: DocumentId) {
        if let Some(job) = &mut self.job
            && job.doc == doc
        {
            job.document_changed = true;
            job.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Stop any job and wait for its thread. Used on exit, so the spooler is
    /// told to discard the job rather than left holding half of it.
    pub fn shut_down(&mut self) {
        if let Some(job) = &mut self.job {
            job.cancel.store(true, Ordering::Relaxed);
            if let Some(thread) = job.thread.take() {
                let _ = thread.join();
            }
        }
    }

    /// The 0-based pages the current choice selects.
    pub fn pages(&self, target: &Target<'_>) -> Result<Vec<PageIndex>> {
        let pages = match self.range {
            Range::All => (0..target.page_count).collect(),
            Range::Current => vec![target.current_page],
            Range::Selected => target.selected.iter().copied().collect(),
            Range::Custom => {
                let count = u32::try_from(target.page_count).unwrap_or(0);
                PageSpec::parse(&self.custom)?
                    .resolve(count)?
                    .into_iter()
                    .filter_map(|n| PageIndex::try_from(n).ok().map(|n| n - 1))
                    .collect()
            }
        };
        Ok(pages
            .into_iter()
            .filter(|p| (0..target.page_count).contains(p))
            .collect())
    }

    /// May `doc`, with `permission`, be printed now? Only "denied" stops it,
    /// and only until the user has said to print that document anyway.
    #[must_use]
    pub fn may_print(&self, doc: DocumentId, permission: PrintPermission) -> bool {
        permission != PrintPermission::Denied || self.override_denied == Some(doc)
    }

    /// How the job should be laid out.
    #[must_use]
    pub fn options(&self, title: &str, permission: PrintPermission) -> JobOptions {
        JobOptions {
            scaling: self.scaling,
            auto_rotate: self.auto_rotate,
            max_dpi: if permission == PrintPermission::LowQuality {
                JobOptions::LOW_QUALITY_DPI
            } else {
                JobOptions::FULL_DPI
            },
            ..JobOptions::new(title)
        }
    }

    /// Start printing `pages` of `doc` on `printer`, on a thread of its own.
    pub fn start(
        &mut self,
        ctx: &Context,
        printer: &Printer,
        renderer: BandRenderer,
        doc: DocumentId,
        pages: Vec<PageToPrint>,
        options: JobOptions,
    ) {
        let total = pages.len();
        let done = Arc::new(AtomicUsize::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let (send, result) = bounded(1);

        let thread = {
            let (done, cancel, ctx, printer) =
                (done.clone(), cancel.clone(), ctx.clone(), printer.clone());
            std::thread::Builder::new()
                .name("ypdf-print".into())
                .spawn(move || {
                    let source = Strips { renderer, doc };
                    let outcome = printer.open().and_then(|mut dc| {
                        ypdf_print::run(&mut dc, &source, &pages, &options, &cancel, &mut |n| {
                            done.store(n, Ordering::Relaxed);
                            ctx.request_repaint();
                        })
                    });
                    let _ = send.send(outcome);
                    ctx.request_repaint();
                })
        };

        match thread {
            Ok(thread) => {
                tracing::info!(printer = %printer.name(), pages = total, "print job started");
                self.error = None;
                self.finished = None;
                // The confirmation was for this job.
                self.override_denied = None;
                self.job = Some(Job {
                    doc,
                    printer: printer.name(),
                    total,
                    done,
                    cancel,
                    document_changed: false,
                    result,
                    thread: Some(thread),
                });
            }
            Err(e) => {
                self.error = Some(format!("Could not start printing: {e}"));
            }
        }
    }

    /// Collect a finished job. Returns an error message for the status bar,
    /// so a failure is seen even with the panel closed.
    pub fn poll(&mut self) -> Option<String> {
        let job = self.job.as_mut()?;
        let outcome = job.result.try_recv().ok()?;
        let job = self.job.take()?;
        if let Some(thread) = job.thread {
            let _ = thread.join();
        }

        let failure = match (outcome, job.document_changed) {
            (Ok(Outcome::Printed { pages, skipped }), _) => {
                tracing::info!(pages, "print job sent");
                let mut message = format!("Sent {pages} page(s) to {}.", job.printer);
                if !skipped.is_empty() {
                    message.push_str(&format!(
                        " Left out page(s) {}: they have no size.",
                        list(&skipped)
                    ));
                }
                self.finished = Some(message);
                return None;
            }
            // Whatever stopped it, the cause was the edit.
            (Ok(Outcome::Cancelled) | Err(_), true) => "The document changed while it was \
                                                        printing, so the job was cancelled. \
                                                        Nothing was printed."
                .to_string(),
            (Ok(Outcome::Cancelled) | Err(Error::Cancelled), false) => {
                tracing::info!("print job cancelled");
                self.finished = Some("Printing cancelled. Nothing was printed.".into());
                return None;
            }
            (Err(e), false) => {
                tracing::warn!("print job failed: {}", e.report().to_human());
                e.message()
            }
        };
        self.error = Some(failure.clone());
        Some(failure)
    }

    /// Draw the panel. Returns what the user asked for, if anything.
    pub fn show(&mut self, ctx: &Context, target: Option<&Target<'_>>) -> Option<Action> {
        if !self.open {
            return None;
        }

        let mut action = None;
        let mut open = self.open;
        egui::Window::new("Print")
            .open(&mut open)
            .resizable(false)
            .default_width(360.0)
            .show(ctx, |ui| {
                action = self.body(ui, target);
            });
        self.open = open;
        action
    }

    fn body(&mut self, ui: &mut Ui, target: Option<&Target<'_>>) -> Option<Action> {
        if let Some(job) = &self.job {
            let done = job.done.load(Ordering::Relaxed).min(job.total);
            ui.label(format!("Printing to {}", job.printer));
            #[expect(clippy::cast_precision_loss, reason = "a progress fraction")]
            let fraction = if job.total == 0 {
                0.0
            } else {
                done as f32 / job.total as f32
            };
            ui.add(
                egui::ProgressBar::new(fraction).text(format!("{done} of {} page(s)", job.total)),
            );
            let cancelling = job.cancel.load(Ordering::Relaxed);
            if ui
                .add_enabled(!cancelling, egui::Button::new("Cancel"))
                .clicked()
            {
                job.cancel.store(true, Ordering::Relaxed);
            }
            if cancelling {
                ui.weak("Stopping…");
            }
            return None;
        }

        let Some(target) = target else {
            ui.weak("Open a document to print it.");
            return None;
        };

        if let Some(error) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        if let Some(finished) = &self.finished {
            ui.label(finished);
        }

        ui.label(egui::RichText::new("Pages").strong());
        ui.radio_value(
            &mut self.range,
            Range::All,
            format!("All {} page(s)", target.page_count),
        );
        ui.radio_value(
            &mut self.range,
            Range::Current,
            format!("Current page ({})", target.current_page + 1),
        );
        ui.add_enabled_ui(!target.selected.is_empty(), |ui| {
            ui.radio_value(
                &mut self.range,
                Range::Selected,
                format!("Selected pages ({})", target.selected.len()),
            )
            .on_disabled_hover_text("Select pages in the thumbnail sidebar first");
        });
        if self.range == Range::Selected && target.selected.is_empty() {
            self.range = Range::All;
        }
        ui.horizontal(|ui| {
            ui.radio_value(&mut self.range, Range::Custom, "Pages");
            let response = ui.add(
                egui::TextEdit::singleline(&mut self.custom)
                    .hint_text("1-3, 7, 10-")
                    .desired_width(140.0),
            );
            if response.gained_focus() || response.changed() {
                self.range = Range::Custom;
            }
        });

        ui.add_space(4.0);
        ui.label(egui::RichText::new("Layout").strong());
        ui.horizontal(|ui| {
            ui.radio_value(&mut self.scaling, Scaling::Fit, "Fit to paper");
            ui.radio_value(&mut self.scaling, Scaling::ActualSize, "Actual size")
                .on_hover_text("Pages too big for the paper are still shrunk to fit");
        });
        ui.checkbox(&mut self.auto_rotate, "Turn pages to match the paper");

        ui.add_space(4.0);
        match target.permission {
            // Not known yet: read from the file when Print is pressed.
            None | Some(PrintPermission::Allowed) => {}
            Some(PrintPermission::LowQuality) => {
                ui.weak("This document only permits low-quality printing: it prints at 150 dpi.");
            }
            Some(PrintPermission::Denied) => {
                ui.colored_label(
                    ui.visuals().warn_fg_color,
                    "The author of this document did not permit printing.",
                );
                let mut anyway = self.override_denied == Some(target.doc);
                if ui.checkbox(&mut anyway, "Print it anyway").changed() {
                    self.override_denied = anyway.then_some(target.doc);
                }
            }
        }
        if target.unsaved {
            ui.weak("Prints what is on screen, including changes that are not saved.");
        }

        let allowed = target
            .permission
            .is_none_or(|p| self.may_print(target.doc, p));
        let mut action = None;
        ui.add_space(4.0);
        if ui
            .add_enabled(
                allowed && target.page_count > 0,
                egui::Button::new("Print…"),
            )
            .on_hover_text("Choose a printer (Ctrl+P)")
            .clicked()
        {
            self.error = None;
            self.finished = None;
            action = Some(Action::Print);
        }
        action
    }
}

/// Feeds the job from the render thread.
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
        let page = PageIndex::try_from(page).map_err(|_| Error::PageOutOfRange {
            requested: page.saturating_add(1),
            pages: 0,
        })?;
        self.renderer
            .render(BandRequest {
                doc: self.doc,
                page,
                width: size.0,
                height: size.1,
                rotation: QuarterTurns(quarter_turns),
                top,
                rows,
            })
            .map(|band| band.bgrx)
    }
}

/// Read the print permission from the file on disk.
///
/// The fallback for files whose flags PDFium's binding cannot classify
/// (AES-256). Parses the whole file, so it runs only when Print is pressed,
/// and only once per document.
pub fn read_permission(source: &Path, password: Option<&str>) -> Result<PrintPermission> {
    let pdf = match password {
        Some(password) => Pdf::open_with_password(source, password)?,
        None => Pdf::open(source)?,
    };
    Ok(permission_from(&ypdf_crypt::security_info(&pdf)))
}

/// What a file's protection says about printing.
fn permission_from(info: &ypdf_crypt::SecurityInfo) -> PrintPermission {
    if !info.encrypted {
        PrintPermission::Allowed
    } else if !info.permissions.print {
        PrintPermission::Denied
    } else if !info.permissions.print_high_quality {
        PrintPermission::LowQuality
    } else {
        PrintPermission::Allowed
    }
}

/// `1, 4, 9` — for page numbers in a message.
fn list(pages: &[u32]) -> String {
    pages
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(selected: &BTreeSet<PageIndex>) -> Target<'_> {
        Target {
            doc: DocumentId::new(),
            page_count: 10,
            current_page: 3,
            selected,
            permission: Some(PrintPermission::Allowed),
            unsaved: false,
        }
    }

    #[test]
    fn each_range_selects_its_pages() {
        let selected: BTreeSet<PageIndex> = [7, 2].into_iter().collect();
        let target = target(&selected);
        let mut panel = PrintPanel::default();

        assert_eq!(panel.pages(&target).unwrap(), (0..10).collect::<Vec<_>>());

        panel.range = Range::Current;
        assert_eq!(panel.pages(&target).unwrap(), vec![3]);

        panel.range = Range::Selected;
        assert_eq!(panel.pages(&target).unwrap(), vec![2, 7]);

        panel.range = Range::Custom;
        panel.custom = "9-, 1, 3-4".into();
        assert_eq!(panel.pages(&target).unwrap(), vec![8, 9, 0, 2, 3]);
    }

    #[test]
    fn a_bad_custom_range_is_an_error_not_an_empty_job() {
        let selected = BTreeSet::new();
        let target = target(&selected);
        let mut panel = PrintPanel {
            range: Range::Custom,
            ..PrintPanel::default()
        };
        for bad in ["", "x", "4-2", "11"] {
            panel.custom = bad.into();
            assert!(panel.pages(&target).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn only_a_denial_stops_printing_until_overridden() {
        let doc = DocumentId::new();
        let mut panel = PrintPanel::default();
        assert!(panel.may_print(doc, PrintPermission::Allowed));
        assert!(panel.may_print(doc, PrintPermission::LowQuality));
        assert!(!panel.may_print(doc, PrintPermission::Denied));
        panel.override_denied = Some(doc);
        assert!(panel.may_print(doc, PrintPermission::Denied));
    }

    /// "Print it anyway" is a confirmation about one file. Another document
    /// that forbids printing has to be confirmed on its own.
    #[test]
    fn overriding_a_denial_does_not_carry_to_another_document() {
        let (first, second) = (DocumentId::new(), DocumentId::new());
        let panel = PrintPanel {
            override_denied: Some(first),
            ..PrintPanel::default()
        };
        assert!(panel.may_print(first, PrintPermission::Denied));
        assert!(!panel.may_print(second, PrintPermission::Denied));
    }

    #[test]
    fn low_quality_permission_caps_the_resolution() {
        let panel = PrintPanel::default();
        assert_eq!(
            panel.options("a.pdf", PrintPermission::LowQuality).max_dpi,
            JobOptions::LOW_QUALITY_DPI
        );
        assert_eq!(
            panel.options("a.pdf", PrintPermission::Allowed).max_dpi,
            JobOptions::FULL_DPI
        );
    }

    /// The fallback for files PDFium cannot classify reads the flags from the
    /// file itself — checked here on the very case it exists for, AES-256.
    #[test]
    fn the_file_fallback_reads_aes_256_flags() {
        use ypdf_crypt::{Algorithm, EncryptSettings, Permissions};

        let dir = std::env::temp_dir().join("ypdf-desktop-print-permission");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/two-pages.pdf");

        let low = Permissions {
            print: true,
            print_high_quality: false,
            ..Permissions::none()
        };
        for (permissions, expected, password) in [
            (Permissions::none(), PrintPermission::Denied, ""),
            (low, PrintPermission::LowQuality, ""),
            (Permissions::all(), PrintPermission::Allowed, "secret"),
        ] {
            let mut pdf = Pdf::open(&fixture).unwrap();
            let bytes = ypdf_crypt::encrypt(
                &mut pdf,
                &EncryptSettings {
                    algorithm: Algorithm::Aes256,
                    user_password: password.into(),
                    owner_password: "owner".into(),
                    permissions,
                },
            )
            .unwrap();
            let path = dir.join("protected.pdf");
            std::fs::write(&path, bytes).unwrap();

            let password = (!password.is_empty()).then_some(password);
            assert_eq!(read_permission(&path, password).unwrap(), expected);
        }

        assert_eq!(
            read_permission(&fixture, None).unwrap(),
            PrintPermission::Allowed,
            "an unprotected file permits printing"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
