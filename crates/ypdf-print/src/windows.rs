//! The Windows print spooler: the printer dialog, a printer device context,
//! and drawing strips onto it.
//!
//! This is the one module in the workspace allowed `unsafe`. Every call into
//! Win32 is a single expression with its own `SAFETY` note, and every pointer
//! handed over either points into a buffer this module owns and has just
//! checked the length of, or is null where the API documents null as valid.

#![allow(
    unsafe_code,
    reason = "GDI and the common print dialog have no safe binding"
)]

use std::ffi::OsStr;
use std::mem::{offset_of, size_of};
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{ERROR_CANCELLED, GlobalFree, HGLOBAL, HWND};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateDCW, DEVMODEW, DIB_RGB_COLORS, DeleteDC,
    GetDeviceCaps, HALFTONE, HDC, HORZRES, LOGPIXELSX, LOGPIXELSY, PHYSICALHEIGHT, PHYSICALOFFSETX,
    PHYSICALOFFSETY, PHYSICALWIDTH, SRCCOPY, SetBrushOrgEx, SetStretchBltMode, StretchDIBits,
    VERTRES,
};
use windows_sys::Win32::Storage::Xps::{AbortDoc, DOCINFOW, EndDoc, EndPage, StartDocW, StartPage};
use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
use windows_sys::Win32::UI::Controls::Dialogs::{
    CommDlgExtendedError, DEVNAMES, PD_HIDEPRINTTOFILE, PD_NOPAGENUMS, PD_NOSELECTION,
    PD_RETURNDEFAULT, PD_USEDEVMODECOPIESANDCOLLATE, PDERR_NODEFAULTPRN, PRINTDLGW, PrintDlgW,
};
use ypdf_core::{Error, Result};

use crate::job::Device;
use crate::layout::Sheet;

/// A printer and the settings chosen for it.
///
/// Holds only owned data, so it can be chosen on the GUI thread and opened on
/// the worker thread that prints.
#[derive(Clone)]
pub struct Printer {
    /// Device name, NUL-terminated UTF-16.
    name: Vec<u16>,
    /// The `DEVMODEW` the dialog returned — paper, orientation, copies, tray —
    /// with the driver's private bytes after it. Kept in `u64`s so the copy is
    /// aligned for the structure it holds.
    devmode: Option<Box<[u64]>>,
}

impl std::fmt::Debug for Printer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Printer")
            .field("name", &self.name())
            .field("settings", &self.devmode.is_some())
            .finish()
    }
}

impl Printer {
    /// A printer by name, with its default settings.
    #[must_use]
    pub fn named(name: &str) -> Self {
        Self {
            name: wide(OsStr::new(name)),
            devmode: None,
        }
    }

    /// The printer's name.
    #[must_use]
    pub fn name(&self) -> String {
        let end = self
            .name
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(self.name.len());
        String::from_utf16_lossy(&self.name[..end])
    }

    /// Ask the user for a printer with the standard Windows print dialog.
    ///
    /// The dialog offers the printer, its properties, and the number of copies;
    /// the page range is chosen in yPDF, so the dialog's own is switched off.
    /// Copies and collation are left to the driver, which does them without
    /// sending every page twice.
    ///
    /// `owner` is the window the dialog belongs to, as a raw `HWND`. Blocks
    /// until the dialog closes. Returns `None` if the user cancelled.
    pub fn choose(owner: Option<isize>) -> Result<Option<Self>> {
        Self::from_dialog(
            owner,
            PD_NOPAGENUMS | PD_NOSELECTION | PD_USEDEVMODECOPIESANDCOLLATE | PD_HIDEPRINTTOFILE,
        )
    }

    /// The default printer with its default settings, without showing anything.
    ///
    /// Goes through the same dialog call as [`Self::choose`] — Windows returns
    /// the default printer's settings instead of showing the dialog — so the
    /// settings it carries are read by exactly the code a user's choice is.
    /// Returns `None` only if the call is somehow cancelled.
    pub fn default_printer() -> Result<Option<Self>> {
        Self::from_dialog(None, PD_RETURNDEFAULT)
    }

    /// Size of the driver settings carried, in bytes, if any: the
    /// `DEVMODEW` structure plus the driver's private data after it.
    #[must_use]
    pub fn settings_size(&self) -> Option<usize> {
        self.devmode.as_ref().map(|buffer| {
            let bytes = buffer.len() * 8;
            // The copy is rounded up to whole u64s; report what the
            // structure itself says it occupies.
            let header = buffer.as_ptr().cast::<u8>();
            // SAFETY: the buffer holds at least the two size fields, checked
            // when it was copied.
            let (size, extra) = unsafe {
                (
                    header
                        .add(offset_of!(DEVMODEW, dmSize))
                        .cast::<u16>()
                        .read_unaligned(),
                    header
                        .add(offset_of!(DEVMODEW, dmDriverExtra))
                        .cast::<u16>()
                        .read_unaligned(),
                )
            };
            (usize::from(size) + usize::from(extra)).min(bytes)
        })
    }

    fn from_dialog(owner: Option<isize>, flags: u32) -> Result<Option<Self>> {
        let mut dialog = PRINTDLGW {
            lStructSize: u32::try_from(size_of::<PRINTDLGW>()).unwrap_or(0),
            hwndOwner: owner.map_or(null_mut(), |h| h as HWND),
            Flags: flags,
            nCopies: 1,
            ..Default::default()
        };

        // SAFETY: `dialog` is a fully initialised PRINTDLGW with its size set,
        // and lives for the whole call.
        let accepted = unsafe { PrintDlgW(&raw mut dialog) } != 0;
        // Whatever the outcome, the two handles are ours to free.
        let _devmode_guard = GlobalHandle(dialog.hDevMode);
        let _names_guard = GlobalHandle(dialog.hDevNames);

        if !accepted {
            // SAFETY: no arguments; reads the dialog library's last error.
            let code = unsafe { CommDlgExtendedError() };
            return match code {
                0 => Ok(None),
                PDERR_NODEFAULTPRN => Err(Error::Backend {
                    backend: "printer",
                    detail: "No printer is installed.".into(),
                }),
                other => Err(Error::Backend {
                    backend: "printer",
                    detail: format!("The print dialog failed (error 0x{other:04X})."),
                }),
            };
        }

        let name = read_device_name(dialog.hDevNames).ok_or_else(|| Error::Backend {
            backend: "printer",
            detail: "The print dialog did not say which printer was chosen.".into(),
        })?;
        Ok(Some(Self {
            name,
            devmode: read_devmode(dialog.hDevMode),
        }))
    }

    /// Open a device context on the printer, ready to start a job.
    pub fn open(&self) -> Result<PrinterDc> {
        let devmode = self
            .devmode
            .as_ref()
            .map_or(null(), |buffer| buffer.as_ptr().cast::<DEVMODEW>());
        // SAFETY: the name is NUL-terminated and owned by `self`; the DEVMODE
        // is either null (use the printer's defaults) or a complete copy of
        // what the dialog returned, `dmSize + dmDriverExtra` bytes long.
        let dc = unsafe { CreateDCW(null(), self.name.as_ptr(), null(), devmode) };
        if dc.is_null() {
            return Err(os_error(&format!(
                "Could not open the printer {}",
                self.name()
            )));
        }
        Ok(PrinterDc {
            dc,
            output: None,
            in_doc: false,
            in_page: false,
        })
    }
}

/// An open printer device context. Aborts any unfinished job and releases the
/// context when dropped.
#[derive(Debug)]
pub struct PrinterDc {
    dc: HDC,
    output: Option<PathBuf>,
    in_doc: bool,
    in_page: bool,
}

impl PrinterDc {
    /// Send the job to a file instead of the printer's port. Only useful for
    /// printers that write files, such as "Microsoft Print to PDF", which
    /// would otherwise ask where to save.
    #[must_use]
    pub fn with_output(mut self, path: PathBuf) -> Self {
        self.output = Some(path);
        self
    }

    fn caps(&self, index: u32) -> i32 {
        // SAFETY: `self.dc` is a live device context for the life of `self`.
        unsafe { GetDeviceCaps(self.dc, i32::try_from(index).unwrap_or(0)) }
    }
}

impl Device for PrinterDc {
    fn sheet(&self) -> Sheet {
        Sheet {
            paper_width: self.caps(PHYSICALWIDTH),
            paper_height: self.caps(PHYSICALHEIGHT),
            offset_x: self.caps(PHYSICALOFFSETX),
            offset_y: self.caps(PHYSICALOFFSETY),
            printable_width: self.caps(HORZRES),
            printable_height: self.caps(VERTRES),
            dpi_x: self.caps(LOGPIXELSX),
            dpi_y: self.caps(LOGPIXELSY),
        }
    }

    fn start_doc(&mut self, title: &str) -> Result<()> {
        let title = wide(OsStr::new(title));
        let output = self.output.as_ref().map(|path| wide(path.as_os_str()));
        let info = DOCINFOW {
            cbSize: i32::try_from(size_of::<DOCINFOW>()).unwrap_or(0),
            lpszDocName: title.as_ptr(),
            lpszOutput: output.as_ref().map_or(null(), |o| o.as_ptr()),
            ..Default::default()
        };
        // SAFETY: `info` and the strings it points to outlive the call.
        let job = unsafe { StartDocW(self.dc, &raw const info) };
        if job <= 0 {
            let error = std::io::Error::last_os_error();
            // A printer that asks where to save, asked and told "cancel".
            if error.raw_os_error() == i32::try_from(ERROR_CANCELLED).ok() {
                return Err(Error::Cancelled);
            }
            return Err(Error::Backend {
                backend: "printer",
                detail: format!("The printer did not accept the job: {error}"),
            });
        }
        self.in_doc = true;
        Ok(())
    }

    fn start_page(&mut self) -> Result<()> {
        // SAFETY: `self.dc` is live and inside a document.
        if unsafe { StartPage(self.dc) } <= 0 {
            return Err(os_error("The printer could not start a page"));
        }
        self.in_page = true;
        // Some drivers reset the context at every page, so the stretching mode
        // is set here rather than once. HALFTONE averages instead of dropping
        // pixels; it needs the brush origin set after it.
        // SAFETY: `self.dc` is live; a null previous-origin pointer is allowed.
        unsafe {
            SetStretchBltMode(self.dc, HALFTONE);
            SetBrushOrgEx(self.dc, 0, 0, null_mut());
        }
        Ok(())
    }

    fn draw(
        &mut self,
        dest: (i32, i32, i32, i32),
        width: u32,
        rows: u32,
        bgrx: &[u8],
    ) -> Result<()> {
        let needed = u64::from(width) * u64::from(rows) * 4;
        if (bgrx.len() as u64) < needed {
            return Err(Error::Backend {
                backend: "printer",
                detail: format!(
                    "A {width}×{rows} strip arrived with {} bytes, needs {needed}.",
                    bgrx.len()
                ),
            });
        }
        let (Ok(src_width), Ok(src_rows)) = (i32::try_from(width), i32::try_from(rows)) else {
            return Err(Error::Backend {
                backend: "printer",
                detail: format!("A {width}×{rows} strip is too large to draw."),
            });
        };

        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: u32::try_from(size_of::<BITMAPINFOHEADER>()).unwrap_or(0),
                biWidth: src_width,
                // Negative: rows run top to bottom, as PDFium wrote them.
                biHeight: -src_rows,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            ..Default::default()
        };
        let (x, y, dest_width, dest_height) = dest;
        // SAFETY: `bgrx` holds at least `width * rows * 4` bytes, checked
        // above, which is exactly what a 32-bit top-down DIB of that size reads.
        let lines = unsafe {
            StretchDIBits(
                self.dc,
                x,
                y,
                dest_width,
                dest_height,
                0,
                0,
                src_width,
                src_rows,
                bgrx.as_ptr().cast(),
                &raw const info,
                DIB_RGB_COLORS,
                SRCCOPY,
            )
        };
        if lines <= 0 {
            return Err(os_error("The printer could not draw part of a page"));
        }
        Ok(())
    }

    fn end_page(&mut self) -> Result<()> {
        // SAFETY: `self.dc` is live and inside a page.
        if unsafe { EndPage(self.dc) } <= 0 {
            return Err(os_error("The printer could not finish a page"));
        }
        self.in_page = false;
        Ok(())
    }

    fn end_doc(&mut self) -> Result<()> {
        // SAFETY: `self.dc` is live and inside a document.
        if unsafe { EndDoc(self.dc) } <= 0 {
            return Err(os_error("The printer could not finish the job"));
        }
        self.in_doc = false;
        Ok(())
    }

    fn abort(&mut self) {
        if self.in_doc {
            // SAFETY: `self.dc` is live; aborting discards the spooled job.
            unsafe { AbortDoc(self.dc) };
            self.in_doc = false;
            self.in_page = false;
        }
    }
}

impl Drop for PrinterDc {
    fn drop(&mut self) {
        self.abort();
        // SAFETY: created by CreateDCW and deleted exactly once, here.
        unsafe { DeleteDC(self.dc) };
    }
}

/// Frees a global memory handle from the print dialog when dropped.
struct GlobalHandle(HGLOBAL);

impl Drop for GlobalHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the dialog allocated it and handed ownership to us.
            unsafe { GlobalFree(self.0) };
        }
    }
}

/// Read the device name out of a `DEVNAMES` block, NUL-terminated.
fn read_device_name(handle: HGLOBAL) -> Option<Vec<u16>> {
    if handle.is_null() {
        return None;
    }
    // SAFETY: a valid handle from the dialog; unlocked below.
    let base = unsafe { GlobalLock(handle) }.cast::<u16>();
    if base.is_null() {
        return None;
    }
    // SAFETY: the bytes are owned by `handle`, still locked, and are read
    // within the block `GlobalSize` reports.
    let size = unsafe { GlobalSize(handle) } / 2;
    let name = (size * 2 >= size_of::<DEVNAMES>()).then(|| {
        // SAFETY: the block holds at least a DEVNAMES header; it may be
        // packed, hence the unaligned read.
        let names = unsafe { base.cast::<DEVNAMES>().read_unaligned() };
        let start = usize::from(names.wDeviceOffset);
        let mut name = Vec::new();
        let mut at = start;
        while at < size {
            // SAFETY: `at` is inside the block.
            let c = unsafe { base.add(at).read_unaligned() };
            if c == 0 {
                break;
            }
            name.push(c);
            at += 1;
        }
        name.push(0);
        name
    });
    // SAFETY: locked above.
    unsafe { GlobalUnlock(handle) };
    name.filter(|n| n.len() > 1)
}

/// Copy a `DEVMODEW` block, driver bytes included, into an aligned buffer.
fn read_devmode(handle: HGLOBAL) -> Option<Box<[u64]>> {
    if handle.is_null() {
        return None;
    }
    // SAFETY: a valid handle from the dialog; unlocked below.
    let base = unsafe { GlobalLock(handle) }.cast::<u8>();
    if base.is_null() {
        return None;
    }
    // SAFETY: the block is owned by `handle` and still locked.
    let available = unsafe { GlobalSize(handle) };
    let copy = (available >= offset_of!(DEVMODEW, dmDriverExtra) + 2).then(|| {
        // SAFETY: both fields lie inside the block, checked just above.
        let (size, extra) = unsafe {
            (
                base.add(offset_of!(DEVMODEW, dmSize))
                    .cast::<u16>()
                    .read_unaligned(),
                base.add(offset_of!(DEVMODEW, dmDriverExtra))
                    .cast::<u16>()
                    .read_unaligned(),
            )
        };
        let length = (usize::from(size) + usize::from(extra)).min(available);
        // A structure too short to hold its own size fields is not one.
        if length < offset_of!(DEVMODEW, dmDriverExtra) + 2 {
            return None;
        }
        let mut buffer = vec![0_u64; length.div_ceil(8)].into_boxed_slice();
        // SAFETY: `length` bytes fit in both the source block and the buffer.
        unsafe {
            std::ptr::copy_nonoverlapping(base, buffer.as_mut_ptr().cast::<u8>(), length);
        }
        Some(buffer)
    });
    let copy = copy.flatten();
    // SAFETY: locked above.
    unsafe { GlobalUnlock(handle) };
    copy
}

fn wide(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain(std::iter::once(0)).collect()
}

fn os_error(what: &str) -> Error {
    Error::Backend {
        backend: "printer",
        detail: format!("{what}: {}", std::io::Error::last_os_error()),
    }
}
