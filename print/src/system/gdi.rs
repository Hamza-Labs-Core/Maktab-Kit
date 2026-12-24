// SPDX-License-Identifier: MPL-2.0
//! Printing through GDI. Windows has no printing of PDF files, so each sheet
//! is drawn at the resolution of the printer, up to 600 dots to the inch, and
//! sent in tiles of its ink. Every driver takes pictures, so every printer
//! prints the same page.
use super::tiles::{Tile, tiles};
use super::{JobOptions, Printer, Sides};
use crate::preview::Preview;
use crate::setup::Paper;
use crate::{Cancel, Error, Printout, Result};
use std::ptr::{null, null_mut};
use std::sync::Arc;
use windows_sys::Win32::Foundation::{ERROR_CANCELLED, ERROR_PRINT_CANCELLED, GetLastError};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, COLORONCOLOR, CreateDCW, DEVMODEW, DIB_RGB_COLORS,
    DM_COLLATE, DM_COLOR, DM_COPIES, DM_DUPLEX, DM_IN_BUFFER, DM_ORIENTATION, DM_OUT_BUFFER,
    DM_PAPERLENGTH, DM_PAPERSIZE, DM_PAPERWIDTH, DMCOLLATE_TRUE, DMCOLOR_COLOR, DMCOLOR_MONOCHROME,
    DMDUP_HORIZONTAL, DMDUP_SIMPLEX, DMDUP_VERTICAL, DeleteDC, GetDeviceCaps, HDC, HORZRES,
    LOGPIXELSX, LOGPIXELSY, PHYSICALHEIGHT, PHYSICALOFFSETX, PHYSICALOFFSETY, PHYSICALWIDTH,
    RGBQUAD, ResetDCW, SRCCOPY, SetStretchBltMode, StretchDIBits, VERTRES,
};
use windows_sys::Win32::Graphics::Printing::{
    ClosePrinter, DocumentPropertiesW, EnumPrintersW, GetDefaultPrinterW, GetPrinterW,
    OpenPrinterW, PRINTER_ENUM_CONNECTIONS, PRINTER_ENUM_LOCAL, PRINTER_HANDLE, PRINTER_INFO_4W,
    PRINTER_INFO_5W,
};
use windows_sys::Win32::Storage::Xps::{
    AbortDoc, DC_COLLATE, DC_COLORDEVICE, DC_COPIES, DC_DUPLEX, DOCINFOW, DeviceCapabilitiesW,
    EndDoc, EndPage, StartDocW, StartPage,
};

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16()
        .filter(|&unit| unit != 0)
        .chain([0])
        .collect()
}

fn failed(what: &str) -> Error {
    // SAFETY: takes nothing and only reads this thread's last error.
    let code = unsafe { GetLastError() };
    // In a window of the driver, or in the queue: nothing went wrong.
    if matches!(code, ERROR_CANCELLED | ERROR_PRINT_CANCELLED) {
        return Error::Cancelled;
    }
    Error::Printer(format!("{what} ({code})"))
}

/// Reads a string that ends in a NUL.
///
/// # Safety
/// `text` is null or points to such a string.
unsafe fn read(text: *const u16) -> String {
    if text.is_null() {
        return String::new();
    }
    let mut length = 0;
    // SAFETY: the caller promises a NUL before the end of the memory.
    unsafe {
        while *text.add(length) != 0 {
            length += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(text, length))
    }
}

fn capability(name: &[u16], which: u16) -> i32 {
    // SAFETY: the name ends in a NUL, and none of the capabilities asked for
    // here writes to an output buffer.
    unsafe { DeviceCapabilitiesW(name.as_ptr(), null(), which, null_mut(), null()) }
}

fn default_printer() -> Option<String> {
    let mut length = 0;
    // SAFETY: a null buffer asks for the length; then the buffer has it.
    unsafe {
        GetDefaultPrinterW(null_mut(), &mut length);
        let mut name = vec![0u16; length as usize];
        if length == 0 || GetDefaultPrinterW(name.as_mut_ptr(), &mut length) == 0 {
            return None;
        }
        Some(read(name.as_ptr()))
    }
}

pub fn printers() -> Result<Vec<Printer>> {
    const FLAGS: u32 = PRINTER_ENUM_LOCAL | PRINTER_ENUM_CONNECTIONS;
    let (mut bytes, mut count) = (0, 0);
    // Level 4 only reads the registry, so a printer that is switched off does
    // not hold up the list.
    // SAFETY: a null buffer of no length asks for the length.
    unsafe {
        EnumPrintersW(FLAGS, null(), 4, null_mut(), 0, &mut bytes, &mut count);
    }
    if bytes == 0 {
        return Ok(Vec::new());
    }
    // In pointers, for the alignment of the entries.
    let mut buffer = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
    // SAFETY: the buffer has at least `bytes` bytes.
    let listed = unsafe {
        EnumPrintersW(
            FLAGS,
            null(),
            4,
            buffer.as_mut_ptr().cast(),
            bytes,
            &mut bytes,
            &mut count,
        )
    };
    if listed == 0 {
        return Err(failed("printer list"));
    }
    let default = default_printer();
    // SAFETY: the call filled the aligned buffer with `count` entries, whose
    // strings lie in the same buffer.
    let entries = unsafe {
        std::slice::from_raw_parts(buffer.as_ptr().cast::<PRINTER_INFO_4W>(), count as usize)
    };
    Ok(entries
        .iter()
        .map(|entry| {
            // SAFETY: as above.
            let name = unsafe { read(entry.pPrinterName) };
            Printer {
                default: default.as_ref() == Some(&name),
                duplex: false,
                color: true,
                title: name.clone(),
                name,
            }
        })
        .collect())
}

/// The printer with what its driver says of it.
pub fn ask(printer: &Printer) -> Printer {
    let name = wide(&printer.name);
    Printer {
        duplex: capability(&name, DC_DUPLEX) == 1,
        // -1 is no answer; most printers have colours.
        color: capability(&name, DC_COLORDEVICE) != 0,
        ..printer.clone()
    }
}

/// A printer that is open for as long as this lives.
struct Open(PRINTER_HANDLE);
impl Open {
    /// The name ends in a NUL.
    fn printer(name: &[u16]) -> Result<Self> {
        let mut handle = PRINTER_HANDLE::default();
        // SAFETY: the name ends in a NUL and the handle is ours to write.
        if unsafe { OpenPrinterW(name.as_ptr(), &mut handle, null()) } == 0 {
            return Err(failed("open printer"));
        }
        Ok(Self(handle))
    }
}
impl Drop for Open {
    fn drop(&mut self) {
        // SAFETY: the handle came from OpenPrinterW and is closed once.
        unsafe {
            ClosePrinter(self.0);
        }
    }
}

/// Where the printer sends its jobs: one port, or several with commas.
pub fn port(printer: &str) -> Result<String> {
    let printer = Open::printer(&wide(printer))?;
    let mut bytes = 0;
    // SAFETY: a null buffer of no length asks for the length.
    unsafe {
        GetPrinterW(printer.0, 5, null_mut(), 0, &mut bytes);
    }
    if (bytes as usize) < size_of::<PRINTER_INFO_5W>() {
        return Err(failed("printer port"));
    }
    // In pointers, for the alignment of the entry.
    let mut buffer = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
    // SAFETY: the buffer has at least `bytes` bytes.
    let told = unsafe { GetPrinterW(printer.0, 5, buffer.as_mut_ptr().cast(), bytes, &mut bytes) };
    if told == 0 {
        return Err(failed("printer port"));
    }
    // SAFETY: the call filled the aligned buffer with one entry, whose strings
    // lie in the same buffer.
    Ok(unsafe { read((*buffer.as_ptr().cast::<PRINTER_INFO_5W>()).pPortName) })
}

/// The settings of a printer: `DEVMODEW`, and after it what its driver keeps.
struct Settings {
    printer: Open,
    name: Vec<u16>,
    buffer: Vec<usize>,
}

impl Settings {
    fn of(printer: &str) -> Result<Self> {
        let name = wide(printer);
        let printer = Open::printer(&name)?;
        let handle = printer.0;
        // SAFETY: without a mode the call returns the size it needs.
        let size = unsafe {
            DocumentPropertiesW(null_mut(), handle, name.as_ptr(), null_mut(), null(), 0)
        };
        if size < size_of::<DEVMODEW>() as i32 {
            return Err(failed("printer settings"));
        }
        let mut buffer = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
        // SAFETY: the buffer has the size the driver asked for.
        let read = unsafe {
            DocumentPropertiesW(
                null_mut(),
                handle,
                name.as_ptr(),
                buffer.as_mut_ptr().cast(),
                null(),
                DM_OUT_BUFFER,
            )
        };
        if read < 0 {
            return Err(failed("printer settings"));
        }
        Ok(Self {
            printer,
            name,
            buffer,
        })
    }

    fn mode(&mut self) -> &mut DEVMODEW {
        // SAFETY: the buffer is aligned, at least as large as a DEVMODEW, and
        // was filled by the driver. Every bit pattern of its fields is valid.
        unsafe { &mut *self.buffer.as_mut_ptr().cast::<DEVMODEW>() }
    }

    /// Lets the driver settle what was changed.
    fn settle(&mut self) -> Result<()> {
        let mode = self.buffer.as_mut_ptr().cast::<DEVMODEW>();
        // SAFETY: the same buffer may be both input and output.
        let settled = unsafe {
            DocumentPropertiesW(
                null_mut(),
                self.printer.0,
                self.name.as_ptr(),
                mode,
                mode,
                DM_IN_BUFFER | DM_OUT_BUFFER,
            )
        };
        if settled < 0 {
            return Err(failed("printer settings"));
        }
        Ok(())
    }

    /// The paper and direction of one sheet.
    fn paper(&mut self, (w, h): (f32, f32)) -> Result<()> {
        // DMPAPER_* and DMORIENT_* of wingdi.h.
        let known = Paper::matching(w, h).and_then(|paper| {
            Some(match paper {
                Paper::Letter => 1,
                Paper::Tabloid => 3,
                Paper::Legal => 5,
                Paper::A3 => 8,
                Paper::A4 => 9,
                Paper::A5 => 11,
                // Windows calls the JIS size B5; the ISO one is given by its
                // measures below.
                Paper::B5 | Paper::Document => return None,
            })
        });
        let mode = self.mode();
        mode.dmFields &= !(DM_PAPERSIZE | DM_PAPERLENGTH | DM_PAPERWIDTH);
        mode.dmFields |= DM_ORIENTATION;
        // SAFETY: a printer uses this member of the union.
        let page = unsafe { &mut mode.Anonymous1.Anonymous1 };
        page.dmOrientation = if w > h { 2 } else { 1 };
        match known {
            Some(paper) => {
                page.dmPaperSize = paper;
                mode.dmFields |= DM_PAPERSIZE;
            }
            None => {
                // Tenths of a millimetre, upright.
                let tenths = |v: f32| (v * 254. / 72.).round().clamp(1., 32_767.) as i16;
                page.dmPaperSize = 0;
                page.dmPaperWidth = tenths(w.min(h));
                page.dmPaperLength = tenths(w.max(h));
                mode.dmFields |= DM_PAPERLENGTH | DM_PAPERWIDTH;
            }
        }
        self.settle()
    }
}

/// A printer context, deleted when dropped, with its document aborted if it
/// was not finished.
struct Context {
    dc: HDC,
    started: bool,
}
impl Drop for Context {
    fn drop(&mut self) {
        // SAFETY: the context is ours and is deleted once.
        unsafe {
            if self.started {
                AbortDoc(self.dc);
            }
            DeleteDC(self.dc);
        }
    }
}

pub fn print(job: &Printout, options: &JobOptions, cancel: &Cancel) -> Result<()> {
    let first = *job.sheets.first().ok_or(Error::NoPages)?;
    let pdf = Preview::open(Arc::new(job.pdf.clone()))?;
    let mut settings = Settings::of(&options.printer)?;
    let copies = options.copies.clamp(1, JobOptions::MAX_COPIES);
    // A driver that cannot repeat the job itself, in order, gets it repeated.
    let by_itself = capability(&settings.name, DC_COPIES) >= i32::from(copies)
        && capability(&settings.name, DC_COLLATE) == 1;
    let repeats = copies > 1 && !by_itself;
    let both = options.sides != Sides::One;
    {
        let mode = settings.mode();
        mode.dmFields |= DM_COPIES | DM_COLLATE | DM_DUPLEX | DM_COLOR;
        mode.Anonymous1.Anonymous1 = {
            // SAFETY: a printer uses this member of the union.
            let mut page = unsafe { mode.Anonymous1.Anonymous1 };
            page.dmCopies = if repeats { 1 } else { copies as i16 };
            page
        };
        mode.dmCollate = DMCOLLATE_TRUE;
        mode.dmDuplex = match options.sides {
            Sides::One => DMDUP_SIMPLEX,
            Sides::LongEdge => DMDUP_VERTICAL,
            Sides::ShortEdge => DMDUP_HORIZONTAL,
        };
        mode.dmColor = if options.color {
            DMCOLOR_COLOR
        } else {
            DMCOLOR_MONOCHROME
        };
    }
    settings.paper(first)?;
    // SAFETY: the name ends in a NUL and the mode is the driver's own.
    let dc = unsafe { CreateDCW(null(), settings.name.as_ptr(), null(), settings.mode()) };
    if dc.is_null() {
        return Err(failed("printer context"));
    }
    let mut context = Context { dc, started: false };
    let title: String = options.title.chars().take(120).collect();
    let title = wide(&title);
    let output = options
        .output
        .as_ref()
        .map(|path| {
            path.to_str()
                .map(wide)
                .ok_or_else(|| Error::File("file name".into()))
        })
        .transpose()?;
    let info = DOCINFOW {
        cbSize: size_of::<DOCINFOW>() as i32,
        lpszDocName: title.as_ptr(),
        lpszOutput: output.as_ref().map_or(null(), |o| o.as_ptr()),
        lpszDatatype: null(),
        fwType: 0,
    };
    // SAFETY: the strings outlive the call.
    if unsafe { StartDocW(dc, &info) } <= 0 {
        return Err(failed("start of the job"));
    }
    context.started = true;
    let mut paper = first;
    let rounds = if repeats { copies } else { 1 };
    let all = job.sheets.len() * usize::from(rounds);
    for repeat in 0..rounds {
        for (index, &sheet) in job.sheets.iter().enumerate() {
            cancel.check()?;
            cancel.tell(usize::from(repeat) * job.sheets.len() + index + 1, all);
            if sheet != paper {
                settings.paper(sheet)?;
                // SAFETY: between pages, with the settings of this printer.
                if unsafe { ResetDCW(dc, settings.mode()) }.is_null() {
                    return Err(failed("paper"));
                }
                paper = sheet;
            }
            // SAFETY: the job was started on this context.
            if unsafe { StartPage(dc) } <= 0 {
                return Err(failed("start of a page"));
            }
            draw(dc, &pdf, index, sheet, options.color, cancel)?;
            // SAFETY: as above.
            if unsafe { EndPage(dc) } <= 0 {
                return Err(failed("end of a page"));
            }
        }
        // The next copy starts on a sheet of its own.
        if repeats && both && job.sheets.len() % 2 == 1 && repeat + 1 < copies {
            // SAFETY: as above.
            if unsafe { StartPage(dc) <= 0 || EndPage(dc) <= 0 } {
                return Err(failed("end of a copy"));
            }
        }
    }
    // SAFETY: as above.
    if unsafe { EndDoc(dc) } <= 0 {
        return Err(failed("end of the job"));
    }
    context.started = false;
    Ok(())
}

/// The rows drawn at once. Each band draws the whole page again and keeps its
/// own part, so many small ones would take long.
const BAND: u32 = 1024;

fn draw(
    dc: HDC,
    pdf: &Preview,
    index: usize,
    (w, h): (f32, f32),
    color: bool,
    cancel: &Cancel,
) -> Result<()> {
    // SAFETY: only reads the context.
    let cap = |which: u32| unsafe { GetDeviceCaps(dc, which as i32) };
    let dots = (cap(LOGPIXELSX).max(72), cap(LOGPIXELSY).max(72));
    let paper = (cap(PHYSICALWIDTH), cap(PHYSICALHEIGHT));
    let offset = (cap(PHYSICALOFFSETX), cap(PHYSICALOFFSETY));
    let printable = (cap(HORZRES), cap(VERTRES));
    // The size of the sheet in dots. On smaller paper than it was made for it
    // shrinks, so that nothing is lost.
    let natural = (w * dots.0 as f32 / 72., h * dots.1 as f32 / 72.);
    let shrink = if paper.0 > 0 && paper.1 > 0 {
        // A rounding error of the driver is not smaller paper.
        let least = (paper.0 as f32 / natural.0).min(paper.1 as f32 / natural.1);
        if least < 0.99 { least } else { 1. }
    } else {
        1.
    };
    // Past 600 dots to the inch a page only takes longer.
    let coarse = (dots.0.max(dots.1) as f32 / 600.).max(1.);
    let scale = (
        dots.0 as f32 / 72. * shrink / coarse,
        dots.1 as f32 / 72. * shrink / coarse,
    );
    let width = (w * scale.0).round().clamp(1., 65_000.) as u32;
    let height = (h * scale.1).round().clamp(1., 65_000.) as u32;
    // SAFETY: a mode of this context.
    unsafe {
        SetStretchBltMode(dc, COLORONCOLOR);
    }
    let mut top = 0;
    while top < height {
        let rows = BAND.min(height - top);
        let mut band = pdf.region(index, scale, (0, top), (width as u16, rows as u16), cancel)?;
        if !color {
            band.to_gray();
        }
        let at = |dot: u32| (dot as f32 * coarse).round() as i32;
        tiles(&band, |tile| {
            cancel.check()?;
            let (left, right) = (at(tile.left), at(tile.left + tile.width));
            let (upper, lower) = (at(top + tile.top), at(top + tile.top + tile.height));
            let (x, y) = (left - offset.0, upper - offset.1);
            let (width, height) = (right - left, lower - upper);
            // All of it in the edge that the printer cannot reach.
            if x + width <= 0
                || y + height <= 0
                || (printable.0 > 0 && x >= printable.0)
                || (printable.1 > 0 && y >= printable.1)
            {
                return Ok(());
            }
            send(dc, tile, [x, y, width, height])
        })?;
        top += rows;
    }
    Ok(())
}

/// The header of a picture, with room for the grays.
#[repr(C)]
struct Header {
    header: BITMAPINFOHEADER,
    grays: [RGBQUAD; 256],
}

/// Draws a tile at `[x, y, width, height]` in the dots of the printer.
fn send(dc: HDC, tile: &Tile, [x, y, width, height]: [i32; 4]) -> Result<()> {
    let info = Header {
        header: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: tile.width as i32,
            // Negative: the first row is the top one.
            biHeight: -(tile.height as i32),
            biPlanes: 1,
            biBitCount: if tile.gray { 8 } else { 24 },
            biCompression: BI_RGB,
            ..Default::default()
        },
        grays: std::array::from_fn(|level| RGBQUAD {
            rgbBlue: level as u8,
            rgbGreen: level as u8,
            rgbRed: level as u8,
            rgbReserved: 0,
        }),
    };
    // SAFETY: the tile has as many rows and bytes as the header says, and the
    // header has the 256 colours that 8 bits to the pixel need.
    let sent = unsafe {
        StretchDIBits(
            dc,
            x,
            y,
            width,
            height,
            0,
            0,
            tile.width as i32,
            tile.height as i32,
            tile.bytes.as_ptr().cast(),
            (&raw const info).cast::<BITMAPINFO>(),
            DIB_RGB_COLORS,
            SRCCOPY,
        )
    };
    if sent == 0 {
        return Err(failed("page"));
    }
    Ok(())
}
