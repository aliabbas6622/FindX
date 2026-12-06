//! Side-pane preview. All file I/O and decoding happens on one worker thread; the UI only
//! sends `Request`s and receives pre-scaled pixel buffers / trimmed text (no GDI handles).
use std::io::Read;
use std::result::Result::Ok;
use std::sync::{mpsc, Arc};
use windows::core::{HSTRING, PCWSTR};
use windows::Data::Pdf::{PdfDocument, PdfPageRenderOptions};
use windows::Storage::{StorageFile, Streams::InMemoryRandomAccessStream};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::GdiPlus::*;
use windows::Win32::System::Com::IStream;
use windows::Win32::System::WinRT::{CreateStreamOverRandomAccessStream, RoInitialize, RO_INIT_MULTITHREADED};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    None,
    Text,
    Pdf,
    Image,
}

pub fn kind_of(name: &str) -> Kind {
    let ext = name.rsplit_once('.').map(|x| x.1.to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "pdf" => Kind::Pdf,
        "png" | "jpg" | "jpeg" | "bmp" | "gif" => Kind::Image,
        "txt" | "md" | "log" | "csv" | "json" | "xml" | "ini" | "toml" | "yaml" | "yml" | "rs" | "py"
        | "js" | "ts" | "c" | "cpp" | "h" | "hpp" | "cs" | "html" | "htm" | "css" | "ps1" | "bat"
        | "cmd" | "sh" | "cfg" | "conf" | "java" | "go" | "sql" | "tsx" | "jsx" | "vim" | "def"
        | "lock" | "gitignore" | "svg" | "tex" => Kind::Text,
        _ => Kind::None,
    }
}

pub struct Request {
    pub gen: u64,
    pub path: String,
    pub w: i32,
    pub h: i32,
    pub lines: usize,
    pub hwnd: isize,
    pub msg: u32,
}

pub enum Body {
    Unavailable,
    Binary,
    Text(Vec<String>),
    /// Premultiplied BGRA, already scaled to fit the pane.
    Image { w: i32, h: i32, px: Vec<u8>, note: String },
}

pub struct Preview {
    pub path: String,
    pub body: Body,
}

type Key = (String, u128, i32, i32, usize);

pub fn spawn() -> mpsc::Sender<Request> {
    let (tx, rx) = mpsc::channel::<Request>();
    std::thread::spawn(move || {
        unsafe {
            let _ = RoInitialize(RO_INIT_MULTITHREADED);
        }
        let mut cache: Vec<(Key, Arc<Preview>)> = Vec::new(); // LRU, newest last
        while let Ok(mut req) = rx.recv() {
            while let Ok(n) = rx.try_recv() {
                req = n; // only the newest selection matters
            }
            let meta = std::fs::metadata(&req.path).ok();
            let mtime = meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            let key: Key = (req.path.clone(), mtime, req.w, req.h, req.lines);
            let pv = if let Some(i) = cache.iter().position(|(k, _)| *k == key) {
                let e = cache.remove(i);
                let p = Arc::clone(&e.1);
                cache.push(e);
                p
            } else {
                let p = Arc::new(Preview {
                    path: req.path.clone(),
                    body: build(&req, meta.map_or(0, |m| m.len())),
                });
                cache.push((key, Arc::clone(&p)));
                if cache.len() > 16 {
                    cache.remove(0);
                }
                p
            };
            let raw = Box::into_raw(Box::new((req.gen, pv)));
            unsafe {
                if PostMessageW(HWND(req.hwnd as *mut _), req.msg, WPARAM(0), LPARAM(raw as isize)).is_err() {
                    drop(Box::from_raw(raw)); // window gone
                }
            }
        }
    });
    tx
}

fn build(req: &Request, len: u64) -> Body {
    match kind_of(&req.path) {
        Kind::Text => read_text(&req.path, req.lines),
        Kind::Image if len <= 200 << 20 => unsafe { image(req) }.unwrap_or(Body::Unavailable),
        Kind::Pdf if len <= 200 << 20 => unsafe { pdf(req) }.unwrap_or(Body::Unavailable),
        _ => Body::Unavailable,
    }
}

fn read_text(path: &str, max_lines: usize) -> Body {
    let mut buf = Vec::new();
    match std::fs::File::open(path) {
        Ok(f) => {
            if f.take(64 * 1024).read_to_end(&mut buf).is_err() {
                return Body::Unavailable;
            }
        }
        Err(_) => return Body::Unavailable,
    }
    let u16s = |b: &[u8], le: bool| -> String {
        let v: Vec<u16> = b
            .chunks_exact(2)
            .map(|c| if le { u16::from_le_bytes([c[0], c[1]]) } else { u16::from_be_bytes([c[0], c[1]]) })
            .collect();
        String::from_utf16_lossy(&v)
    };
    let text = if buf.starts_with(&[0xEF, 0xBB, 0xBF]) {
        String::from_utf8_lossy(&buf[3..]).into_owned()
    } else if buf.starts_with(&[0xFF, 0xFE]) {
        u16s(&buf[2..], true)
    } else if buf.starts_with(&[0xFE, 0xFF]) {
        u16s(&buf[2..], false)
    } else if buf[..buf.len().min(4096)].contains(&0) {
        return Body::Binary;
    } else {
        String::from_utf8_lossy(&buf).into_owned()
    };
    let lines = text
        .lines()
        .take(max_lines)
        .map(|l| {
            let mut out = String::new();
            let mut col = 0;
            for c in l.chars().take(300) {
                if c == '\t' {
                    let n = 4 - col % 4;
                    out.extend(std::iter::repeat(' ').take(n));
                    col += n;
                } else {
                    out.push(if c.is_control() { ' ' } else { c });
                    col += 1;
                }
            }
            out
        })
        .collect();
    Body::Text(lines)
}

/// Scales `img` to fit (mw x mh, never upscaled) and copies out premultiplied BGRA.
unsafe fn scaled(img: *mut GpImage, mw: i32, mh: i32) -> Option<(i32, i32, Vec<u8>)> {
    let (mut sw, mut sh) = (0u32, 0u32);
    let _ = GdipGetImageWidth(img, &mut sw);
    let _ = GdipGetImageHeight(img, &mut sh);
    if sw == 0 || sh == 0 {
        return None;
    }
    let k = (mw as f32 / sw as f32).min(mh as f32 / sh as f32).min(1.0);
    let (w, h) = (((sw as f32 * k) as i32).max(1), ((sh as f32 * k) as i32).max(1));
    let mut dst: *mut GpBitmap = std::ptr::null_mut();
    let _ = GdipCreateBitmapFromScan0(w, h, 0, 0x000E200B, None, &mut dst);
    if dst.is_null() {
        return None;
    }
    let mut g: *mut GpGraphics = std::ptr::null_mut();
    let _ = GdipGetImageGraphicsContext(dst as *mut GpImage, &mut g);
    let _ = GdipSetInterpolationMode(g, InterpolationModeHighQualityBicubic);
    let _ = GdipDrawImageRectI(g, img, 0, 0, w, h);
    let _ = GdipDeleteGraphics(g);
    let rc = Rect { X: 0, Y: 0, Width: w, Height: h };
    let mut bd = BitmapData::default();
    let mut out = None;
    if GdipBitmapLockBits(dst, &rc, 1, 0x000E200B, &mut bd) == Status(0) {
        let mut px = vec![0u8; (w * h * 4) as usize];
        for y in 0..h as usize {
            let src = (bd.Scan0 as *const u8).offset(y as isize * bd.Stride as isize);
            std::ptr::copy_nonoverlapping(src, px.as_mut_ptr().add(y * w as usize * 4), w as usize * 4);
        }
        let _ = GdipBitmapUnlockBits(dst, &mut bd);
        out = Some((w, h, px));
    }
    let _ = GdipDisposeImage(dst as *mut GpImage);
    out
}

unsafe fn image(req: &Request) -> Option<Body> {
    let wp: Vec<u16> = req.path.encode_utf16().chain(Some(0)).collect();
    let mut bmp: *mut GpBitmap = std::ptr::null_mut();
    let _ = GdipCreateBitmapFromFile(PCWSTR(wp.as_ptr()), &mut bmp);
    if bmp.is_null() {
        return None;
    }
    let (mut sw, mut sh) = (0u32, 0u32);
    let _ = GdipGetImageWidth(bmp as *mut GpImage, &mut sw);
    let _ = GdipGetImageHeight(bmp as *mut GpImage, &mut sh);
    let r = scaled(bmp as *mut GpImage, req.w, req.h);
    let _ = GdipDisposeImage(bmp as *mut GpImage);
    let (w, h, px) = r?;
    Some(Body::Image { w, h, px, note: format!("{sw} x {sh}") })
}

unsafe fn pdf(req: &Request) -> Option<Body> {
    let file = StorageFile::GetFileFromPathAsync(&HSTRING::from(req.path.as_str())).ok()?.get().ok()?;
    let doc = PdfDocument::LoadFromFileAsync(&file).ok()?.get().ok()?;
    let pages = doc.PageCount().ok()?;
    let page = doc.GetPage(0).ok()?;
    let opts = PdfPageRenderOptions::new().ok()?;
    opts.SetDestinationWidth(req.w.clamp(64, 1200) as u32).ok()?;
    let stream = InMemoryRandomAccessStream::new().ok()?;
    page.RenderWithOptionsToStreamAsync(&stream, &opts).ok()?.get().ok()?;
    let istream: IStream = CreateStreamOverRandomAccessStream(&stream).ok()?;
    let mut bmp: *mut GpBitmap = std::ptr::null_mut();
    let _ = GdipCreateBitmapFromStream(&istream, &mut bmp);
    if bmp.is_null() {
        return None;
    }
    let r = scaled(bmp as *mut GpImage, req.w, req.h);
    let _ = GdipDisposeImage(bmp as *mut GpImage);
    let (w, h, px) = r?;
    Some(Body::Image { w, h, px, note: format!("Page 1 of {pages}") })
}
