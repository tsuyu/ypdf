//! Printing (spec §2.1, "Print PDF").
//!
//! Two halves, split along the line between arithmetic and the operating
//! system:
//!
//! * [`layout`] and [`job`] are plain Rust on every platform: where a page goes
//!   on the sheet, how big its raster is, how it is cut into strips, and the
//!   loop that walks a job through a [`Device`]. They are what the tests cover.
//! * `windows` talks to the print spooler: the printer dialog, a printer device
//!   context, and drawing strips onto it. It is the only code in the workspace
//!   allowed `unsafe`, and the only part that cannot be tested without a
//!   printer.
//!
//! Pages arrive as rasters, not as vector drawing commands. The PDFium binding
//! keeps the handles that `FPDF_RenderPage` needs private, so the page is
//! rendered at the printer's resolution — a strip at a time, because a whole
//! page at 600 dpi is over a hundred megabytes — and the strips are drawn onto
//! the printer.

pub mod job;
pub mod layout;
#[cfg(windows)]
mod windows;

pub use job::{Device, JobOptions, Outcome, PageToPrint, StripSource, run};
pub use layout::{Placement, Scaling, Sheet};
#[cfg(windows)]
pub use windows::{Printer, PrinterDc};
