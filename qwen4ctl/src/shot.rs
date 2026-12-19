//! 截图：GDI 抓屏、PNG 读写、剪贴板、WinRT OCR（经 PowerShell）、框选/窗口选择覆盖层。
//!
//! 设计取舍：
//! - 抓屏用裸 Win32 GDI FFI（不引入新依赖），PNG 读写用 `image`（仅 png 特性）。
//! - OCR 走 Windows 内置 `Windows.Media.Ocr`（离线、免费、随系统语言包），通过
//!   PowerShell 子进程调用，文本写文件回传，避免控制台编码问题。
//! - 框选/窗口选择用「先抓一张整屏快照，再在快照上选区」的方案：不依赖透明窗口，
//!   所见即所得，选完直接从快照裁剪，避免二次抓屏把覆盖层拍进去。

use eframe::egui;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::process::Command;

type Hdc = *mut c_void;
type Hgdiobj = *mut c_void;
type Hwnd = *mut c_void;
type Hglobal = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Rect32 {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[repr(C)]
struct BitmapInfoHeader {
    bi_size: u32,
    bi_width: i32,
    bi_height: i32,
    bi_planes: u16,
    bi_bit_count: u16,
    bi_compression: u32,
    bi_size_image: u32,
    bi_x_pels_per_meter: i32,
    bi_y_pels_per_meter: i32,
    bi_clr_used: u32,
    bi_clr_important: u32,
}

#[repr(C)]
struct BitmapInfo {
    header: BitmapInfoHeader,
    colors: [u32; 3],
}

const SRCCOPY: u32 = 0x00CC_0020;
const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
const GMEM_MOVEABLE: u32 = 0x2000;
const DWMWA_EXTENDED_FRAME_BOUNDS: u32 = 9;

#[link(name = "user32")]
extern "system" {
    fn GetDC(hwnd: Hwnd) -> Hdc;
    fn ReleaseDC(hwnd: Hwnd, hdc: Hdc) -> i32;
    fn GetSystemMetrics(idx: i32) -> i32;
    fn OpenClipboard(hwnd: Hwnd) -> i32;
    fn CloseClipboard() -> i32;
    fn EmptyClipboard() -> i32;
    fn SetClipboardData(format: u32, data: *mut c_void) -> *mut c_void;
    fn GetClipboardData(format: u32) -> *mut c_void;
    fn EnumWindows(cb: extern "system" fn(Hwnd, isize) -> i32, lparam: isize) -> i32;
    fn GetWindowRect(hwnd: Hwnd, rect: *mut Rect32) -> i32;
    fn IsWindowVisible(hwnd: Hwnd) -> i32;
    fn GetWindowThreadProcessId(hwnd: Hwnd, pid: *mut u32) -> u32;
    fn GetWindowTextLengthW(hwnd: Hwnd) -> i32;
    fn GetWindowTextW(hwnd: Hwnd, buf: *mut u16, max: i32) -> i32;
    fn ShowWindow(hwnd: Hwnd, cmd: i32) -> i32;
    fn SetForegroundWindow(hwnd: Hwnd) -> i32;
}

#[link(name = "gdi32")]
extern "system" {
    fn CreateCompatibleDC(hdc: Hdc) -> Hdc;
    fn CreateDIBSection(
        hdc: Hdc,
        bmi: *const BitmapInfo,
        usage: u32,
        bits: *mut *mut c_void,
        section: *mut c_void,
        offset: u32,
    ) -> Hgdiobj;
    fn SelectObject(hdc: Hdc, obj: Hgdiobj) -> Hgdiobj;
    fn BitBlt(dst: Hdc, x: i32, y: i32, w: i32, h: i32, src: Hdc, sx: i32, sy: i32, rop: u32) -> i32;
    fn DeleteObject(obj: Hgdiobj) -> i32;
    fn DeleteDC(hdc: Hdc) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn GlobalAlloc(flags: u32, bytes: usize) -> Hglobal;
    fn GlobalLock(h: Hglobal) -> *mut c_void;
    fn GlobalUnlock(h: Hglobal) -> i32;
}

#[link(name = "dwmapi")]
extern "system" {
    fn DwmGetWindowAttribute(hwnd: Hwnd, attr: u32, data: *mut c_void, size: u32) -> i32;
}

/// 一张 RGBA 位图（每像素 4 字节，顺序 R,G,B,A）
pub struct Shot {
    pub rgba: Vec<u8>,
    pub w: u32,
    pub h: u32,
}

/// 主屏幕物理像素尺寸
pub fn primary_size() -> (i32, i32) {
    unsafe { (GetSystemMetrics(0), GetSystemMetrics(1)) }
}

/// 虚拟桌面物理像素范围 (x, y, w, h)，多屏时覆盖全部显示器
pub fn virtual_rect() -> (i32, i32, i32, i32) {
    unsafe {
        let x = GetSystemMetrics(76);
        let y = GetSystemMetrics(77);
        let w = GetSystemMetrics(78);
        let h = GetSystemMetrics(79);
        if w > 0 && h > 0 { (x, y, w, h) } else {
            let (pw, ph) = primary_size();
            (0, 0, pw, ph)
        }
    }
}

/// 抓取屏幕指定矩形（物理像素，左上角为原点）
pub fn capture(x: i32, y: i32, w: i32, h: i32) -> Option<Shot> {
    if w <= 0 || h <= 0 {
        return None;
    }
    unsafe {
        let hdc = GetDC(std::ptr::null_mut());
        if hdc.is_null() {
            return None;
        }
        let mdc = CreateCompatibleDC(hdc);
        let bmi = BitmapInfo {
            header: BitmapInfoHeader {
                bi_size: std::mem::size_of::<BitmapInfoHeader>() as u32,
                bi_width: w,
                bi_height: -h, // top-down
                bi_planes: 1,
                bi_bit_count: 32,
                bi_compression: 0,
                bi_size_image: 0,
                bi_x_pels_per_meter: 0,
                bi_y_pels_per_meter: 0,
                bi_clr_used: 0,
                bi_clr_important: 0,
            },
            colors: [0; 3],
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let hbmp = CreateDIBSection(hdc, &bmi, 0, &mut bits, std::ptr::null_mut(), 0);
        if hbmp.is_null() || bits.is_null() {
            DeleteDC(mdc);
            ReleaseDC(std::ptr::null_mut(), hdc);
            return None;
        }
        let old = SelectObject(mdc, hbmp);
        BitBlt(mdc, 0, 0, w, h, hdc, x, y, SRCCOPY);
        let n = (w as usize) * (h as usize);
        let src = std::slice::from_raw_parts(bits as *const u8, n * 4);
        let mut rgba = vec![0u8; n * 4];
        for i in 0..n {
            rgba[i * 4] = src[i * 4 + 2];
            rgba[i * 4 + 1] = src[i * 4 + 1];
            rgba[i * 4 + 2] = src[i * 4];
            rgba[i * 4 + 3] = 255;
        }
        SelectObject(mdc, old);
        DeleteObject(hbmp);
        DeleteDC(mdc);
        ReleaseDC(std::ptr::null_mut(), hdc);
        Some(Shot {
            rgba,
            w: w as u32,
            h: h as u32,
        })
    }
}

/// 抓主屏幕整屏
pub fn capture_primary() -> Option<Shot> {
    let (w, h) = primary_size();
    capture(0, 0, w, h)
}

/// 抓整个虚拟桌面（含所有显示器）
pub fn capture_virtual() -> Option<Shot> {
    let (x, y, w, h) = virtual_rect();
    capture(x, y, w, h)
}

/// 从位图裁剪矩形（自动夹到边界内）
pub fn crop(src: &Shot, x: u32, y: u32, w: u32, h: u32) -> Shot {
    let x = x.min(src.w.saturating_sub(1));
    let y = y.min(src.h.saturating_sub(1));
    let w = w.max(1).min(src.w - x);
    let h = h.max(1).min(src.h - y);
    let mut out = vec![0u8; (w as usize) * (h as usize) * 4];
    for row in 0..h as usize {
        let s = ((y as usize + row) * src.w as usize + x as usize) * 4;
        let d = row * (w as usize) * 4;
        out[d..d + (w as usize) * 4].copy_from_slice(&src.rgba[s..s + (w as usize) * 4]);
    }
    Shot {
        rgba: out,
        w,
        h,
    }
}

/// 保存 PNG
pub fn save_png(path: &Path, s: &Shot) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    image::save_buffer(path, &s.rgba, s.w, s.h, image::ColorType::Rgba8)
        .map_err(|e| format!("保存 PNG 失败：{e}"))
}

/// 读取 PNG 为 RGBA 位图
pub fn load_png(path: &Path) -> Result<Shot, String> {
    let img = image::open(path).map_err(|e| format!("读取图片失败：{e}"))?;
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    Ok(Shot {
        rgba: rgba.into_raw(),
        w,
        h,
    })
}

/// 把位图以 CF_DIB 形式放进剪贴板（失败静默忽略）
pub fn copy_to_clipboard(s: &Shot) {
    unsafe {
        let w = s.w as i32;
        let h = s.h as i32;
        let row_bytes = (s.w as usize) * 4;
        let n = (s.w as usize) * (s.h as usize);
        let hdr = BitmapInfoHeader {
            bi_size: std::mem::size_of::<BitmapInfoHeader>() as u32,
            bi_width: w,
            bi_height: h, // bottom-up
            bi_planes: 1,
            bi_bit_count: 32,
            bi_compression: 0,
            bi_size_image: (n * 4) as u32,
            bi_x_pels_per_meter: 0,
            bi_y_pels_per_meter: 0,
            bi_clr_used: 0,
            bi_clr_important: 0,
        };
        let total = std::mem::size_of::<BitmapInfoHeader>() + n * 4;
        let hmem = GlobalAlloc(GMEM_MOVEABLE, total);
        if hmem.is_null() {
            return;
        }
        let p = GlobalLock(hmem);
        if p.is_null() {
            return;
        }
        std::ptr::copy_nonoverlapping(
            &hdr as *const BitmapInfoHeader as *const u8,
            p as *mut u8,
            std::mem::size_of::<BitmapInfoHeader>(),
        );
        let dst = (p as *mut u8).add(std::mem::size_of::<BitmapInfoHeader>());
        for row in 0..h as usize {
            let src_row = h as usize - 1 - row;
            let srow = &s.rgba[src_row * row_bytes..(src_row + 1) * row_bytes];
            let drow = std::slice::from_raw_parts_mut(dst.add(row * row_bytes), row_bytes);
            for x in 0..s.w as usize {
                drow[x * 4] = srow[x * 4 + 2];
                drow[x * 4 + 1] = srow[x * 4 + 1];
                drow[x * 4 + 2] = srow[x * 4];
                drow[x * 4 + 3] = 255;
            }
        }
        GlobalUnlock(hmem);
        if OpenClipboard(std::ptr::null_mut()) != 0 {
            EmptyClipboard();
            SetClipboardData(CF_DIB, hmem);
            CloseClipboard();
        }
    }
}

/// 读取剪贴板纯文本（供输入框右键菜单「粘贴」使用）
pub fn get_clipboard_text() -> Option<String> {
    unsafe {
        let mut opened = false;
        for _ in 0..5 {
            if OpenClipboard(std::ptr::null_mut()) != 0 {
                opened = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        if !opened {
            return None;
        }
        let h = GetClipboardData(CF_UNICODETEXT);
        let mut out = None;
        if !h.is_null() {
            let p = GlobalLock(h as Hglobal);
            if !p.is_null() {
                let ptr = p as *const u16;
                let len = (0..).take_while(|&i| *ptr.add(i) != 0).count();
                out = Some(String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len)));
                GlobalUnlock(h as Hglobal);
            }
        }
        CloseClipboard();
        out
    }
}

/// 本进程的主窗口句柄（用于截图结束后把主窗口唤回前台）
pub fn own_window() -> isize {
    let mut found: isize = 0;
    extern "system" fn cb(hwnd: Hwnd, lparam: isize) -> i32 {
        unsafe {
            let slot = &mut *(lparam as *mut isize);
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if pid != std::process::id() || IsWindowVisible(hwnd) == 0 {
                return 1;
            }
            let mut buf = [0u16; 64];
            let n = GetWindowTextW(hwnd, buf.as_mut_ptr(), 64);
            if n <= 0 {
                return 1;
            }
            *slot = hwnd as isize;
            0
        }
    }
    unsafe {
        EnumWindows(cb, &mut found as *mut isize as isize);
    }
    found
}

/// 把本进程的覆盖层窗口提到最前（fullscreen + always_on_top 有时仍被其它窗口盖住）
pub fn focus_overlay() {
    extern "system" fn cb(hwnd: Hwnd, lparam: isize) -> i32 {
        unsafe {
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if pid != std::process::id() {
                return 1;
            }
            let mut buf = [0u16; 64];
            let n = GetWindowTextW(hwnd, buf.as_mut_ptr(), 64);
            if n <= 0 {
                return 1;
            }
            let title = String::from_utf16_lossy(&buf[..n as usize]);
            if title.contains("截图") {
                ShowWindow(hwnd, 3); // SW_MAXIMIZE
                SetForegroundWindow(hwnd);
                return 0;
            }
            1
        }
    }
    unsafe {
        EnumWindows(cb, 0);
    }
}

/// 唤回并聚焦指定窗口（截图覆盖层结束时调用，避免主窗口一直隐藏）
pub fn restore_window(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    unsafe {
        ShowWindow(hwnd as Hwnd, 5);
        SetForegroundWindow(hwnd as Hwnd);
    }
}

/// 可见顶层窗口矩形（物理像素，按 Z 序从上到下），排除本进程
fn list_windows(ox: i32, oy: i32) -> Vec<[i32; 4]> {
    let mut out: Vec<[i32; 4]> = Vec::new();
    extern "system" fn cb(hwnd: Hwnd, lparam: isize) -> i32 {
        unsafe {
            let list = &mut *(lparam as *mut Vec<[i32; 4]>);
            if IsWindowVisible(hwnd) == 0 {
                return 1;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if pid == std::process::id() {
                return 1;
            }
            if GetWindowTextLengthW(hwnd) <= 0 {
                return 1;
            }
            let mut r = Rect32::default();
            let mut ok = false;
            if DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                &mut r as *mut Rect32 as *mut c_void,
                std::mem::size_of::<Rect32>() as u32,
            ) == 0
                && r.right > r.left
                && r.bottom > r.top
            {
                ok = true;
            }
            if !ok {
                if GetWindowRect(hwnd, &mut r) == 0 {
                    return 1;
                }
            }
            let w = r.right - r.left;
            let h = r.bottom - r.top;
            if w < 40 || h < 40 {
                return 1;
            }
            list.push([r.left, r.top, w, h]);
            1
        }
    }
    unsafe {
        EnumWindows(cb, &mut out as *mut Vec<[i32; 4]> as isize);
    }
    for w in out.iter_mut() {
        w[0] -= ox;
        w[1] -= oy;
    }
    out
}

/// OCR 脚本（纯 ASCII，避免 PS 5.1 读取无 BOM UTF-8 中文注释时吞换行）
const OCR_PS: &str = r#"param([string]$Path, [string]$Out)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Runtime.WindowsRuntime
$null = [Windows.Storage.StorageFile,Windows.Storage.StorageFile,ContentType=WindowsRuntime]
$null = [Windows.Graphics.Imaging.BitmapDecoder,Windows.Graphics.Imaging.BitmapDecoder,ContentType=WindowsRuntime]
$null = [Windows.Media.Ocr.OcrEngine,Windows.Media.Ocr,ContentType=WindowsRuntime]
function Await($Task, $Type) {
  $m = ([System.WindowsRuntimeSystemExtensions].GetMethods() | Where-Object {
    $_.Name -eq 'AsTask' -and $_.GetParameters().Count -eq 1 -and
    $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncOperation`1' })[0]
  $g = $m.MakeGenericMethod($Type)
  $t = $g.Invoke($null, @($Task))
  $t.Wait(-1) | Out-Null
  $t.Result
}
$file = Await ([Windows.Storage.StorageFile]::GetFileFromPathAsync($Path)) ([Windows.Storage.StorageFile])
$stream = Await ($file.OpenAsync([Windows.Storage.FileAccessMode]::Read)) ([Windows.Storage.Streams.IRandomAccessStream])
$dec = Await ([Windows.Graphics.Imaging.BitmapDecoder]::CreateAsync($stream)) ([Windows.Graphics.Imaging.BitmapDecoder])
$bmp = Await ($dec.GetSoftwareBitmapAsync()) ([Windows.Graphics.Imaging.SoftwareBitmap])
$engine = [Windows.Media.Ocr.OcrEngine]::TryCreateFromUserProfileLanguages()
if ($null -eq $engine) { [System.IO.File]::WriteAllText($Out, '', (New-Object System.Text.UTF8Encoding($false))); exit 2 }
$res = Await ($engine.RecognizeAsync($bmp)) ([Windows.Media.Ocr.OcrResult])
$text = ($res.Lines | ForEach-Object { $_.Text }) -join "`n"
[System.IO.File]::WriteAllText($Out, $text, (New-Object System.Text.UTF8Encoding($false)))
"#;

// ---------------------------------------------------------------------------
// 可选视觉模型 Qwen3-VL-32B OCR（OpenAI 兼容网关，失败时回退 Windows OCR）
// 第三方网关地址与密钥不随仓库分发，请通过环境变量配置。
// ---------------------------------------------------------------------------

const VLM_PROMPT: &str = "请提取图片中的全部文字，按阅读顺序逐行输出，不要翻译、不要解释。";
const VLM_KEY_DEFAULT: &str = "";
const VLM_MODEL_DEFAULT: &str = "qwen3-vl-32b-base";
/// 第一保障：配置了 QWEN4CTL_OCR_URL 时使用的 Qwen3-VL-32B（OpenAI 兼容网关）
const VLM_URLS: &[&str] = &[];
/// 第二保障：环境变量配置的 OpenAI 兼容网关（HTTPS 经系统 curl 调用），默认不启用
pub(crate) const VLM_OPENKODO_URL: &str = "";
pub(crate) const VLM_OPENKODO_KEY: &str = "";
const VLM_OPENKODO_MODEL: &str = "deepseek-v4.1-flash-1214";

/// 按扩展名识别常见图片格式（OCR 只需 MIME，非 PNG 不强制本地解码）
pub fn image_mime(path: &Path) -> Option<&'static str> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "bmp" => Some("image/bmp"),
        "gif" => Some("image/gif"),
        _ => None,
    }
}

fn b64_encode(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity((data.len() + 2) / 3 * 4);
    for c in data.chunks(3) {
        let n = ((c[0] as u32) << 16)
            | ((c.get(1).copied().unwrap_or(0) as u32) << 8)
            | c.get(2).copied().unwrap_or(0) as u32;
        s.push(T[((n >> 18) & 63) as usize] as char);
        s.push(T[((n >> 12) & 63) as usize] as char);
        s.push(if c.len() > 1 { T[((n >> 6) & 63) as usize] as char } else { '=' });
        s.push(if c.len() > 2 { T[(n & 63) as usize] as char } else { '=' });
    }
    s
}

pub(crate) fn json_unescape(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        i += 1;
        if c != '\\' {
            out.push(c);
            continue;
        }
        if i >= chars.len() {
            break;
        }
        let e = chars[i];
        i += 1;
        match e {
            'n' => out.push('\n'),
            't' => out.push('\t'),
            'r' => out.push('\r'),
            'b' => out.push('\u{8}'),
            'f' => out.push('\u{c}'),
            '"' => out.push('"'),
            '\\' => out.push('\\'),
            '/' => out.push('/'),
            'u' => {
                let hex: String = chars.get(i..i + 4).unwrap_or(&[]).iter().collect();
                i += 4;
                if let Ok(cp) = u32::from_str_radix(&hex, 16) {
                    let mut cp = cp;
                    if (0xD800..0xDC00).contains(&cp)
                        && chars.get(i) == Some(&'\\')
                        && chars.get(i + 1) == Some(&'u')
                    {
                        let h2: String = chars.get(i + 2..i + 6).unwrap_or(&[]).iter().collect();
                        if let Ok(lo) = u32::from_str_radix(&h2, 16) {
                            if (0xDC00..0xE000).contains(&lo) {
                                cp = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                                i += 6;
                            }
                        }
                    }
                    if let Some(ch) = char::from_u32(cp) {
                        out.push(ch);
                    }
                }
            }
            other => out.push(other),
        }
    }
    out
}

pub(crate) fn extract_message_content(json: &str) -> Option<String> {
    let ci = json.find("\"choices\"")?;
    let tail = &json[ci..];
    let mi = tail.find("\"message\"")?;
    let m = &tail[mi + "\"message\"".len()..];
    let key = "\"content\"";
    let mut pos = 0;
    while let Some(off) = m[pos..].find(key) {
        let k = pos + off;
        let after_key = &m[k + key.len()..];
        let Some(after_colon) = after_key.trim_start().strip_prefix(':') else {
            pos = k + key.len();
            continue;
        };
        let rest = after_colon.trim_start();
        let Some(rest) = rest.strip_prefix('"') else {
            pos = k + key.len();
            continue;
        };
        let bytes = rest.as_bytes();
        let mut i = 0;
        let mut esc = false;
        while i < bytes.len() {
            let b = bytes[i];
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                break;
            }
            i += 1;
        }
        if i >= bytes.len() {
            return None;
        }
        return Some(json_unescape(&rest[..i]));
    }
    None
}

fn dechunk(mut b: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let Some(p) = b.windows(2).position(|w| w == b"\r\n") else { break };
        let line = String::from_utf8_lossy(&b[..p]);
        let size = usize::from_str_radix(line.split(';').next().unwrap_or("").trim(), 16).unwrap_or(0);
        b = &b[p + 2..];
        if size == 0 || b.len() < size {
            break;
        }
        out.extend_from_slice(&b[..size]);
        b = &b[size..];
        if b.starts_with(b"\r\n") {
            b = &b[2..];
        }
    }
    out
}

fn vlm_body(model: &str, mime: &str, img: &[u8]) -> String {
    let data = format!("data:{mime};base64,{}", b64_encode(img));
    format!(
        "{{\"model\":\"{}\",\"messages\":[{{\"role\":\"user\",\"content\":[{{\"type\":\"image_url\",\"image_url\":{{\"url\":\"{}\"}}}},{{\"type\":\"text\",\"text\":\"{}\"}}]}}],\"max_tokens\":2048,\"temperature\":0,\"stream\":false}}",
        model, data, VLM_PROMPT
    )
}

fn parse_vlm_content(text: &str) -> Option<String> {
    let content = extract_message_content(text)?.trim().to_string();
    if content.is_empty() { None } else { Some(content) }
}

fn vlm_ocr_at(url: &str, mime: &str, img: &[u8]) -> Option<String> {
    use std::io::{Read, Write};
    use std::net::{TcpStream, ToSocketAddrs};
    use std::time::Duration;
    let rest = url.strip_prefix("http://")?;
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().ok()?),
        None => (hostport, 80),
    };
    let sock = (host, port).to_socket_addrs().ok()?.next()?;
    let mut stream = TcpStream::connect_timeout(&sock, Duration::from_secs(5)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(120)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let key = std::env::var("QWEN4CTL_OCR_KEY").unwrap_or_else(|_| VLM_KEY_DEFAULT.to_string());
    if key.trim().is_empty() {
        return None;
    }
    let model = std::env::var("QWEN4CTL_OCR_MODEL").unwrap_or_else(|_| VLM_MODEL_DEFAULT.to_string());
    let body = vlm_body(&model, mime, img);
    let req = format!(
        "POST {path}/chat/completions HTTP/1.1\r\nHost: {hostport}\r\nAuthorization: Bearer {key}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.as_bytes().len(),
        body
    );
    if stream.write_all(req.as_bytes()).is_err() {
        return None;
    }
    let mut raw = Vec::new();
    if stream.read_to_end(&mut raw).is_err() || raw.is_empty() {
        return None;
    }
    let hend = raw.windows(4).position(|w| w == b"\r\n\r\n")? + 4;
    let head = String::from_utf8_lossy(&raw[..hend]).to_ascii_lowercase();
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    if status != 200 {
        return None;
    }
    let mut body = raw[hend..].to_vec();
    if head.contains("transfer-encoding: chunked") {
        body = dechunk(&body);
    }
    let text = String::from_utf8_lossy(&body).to_string();
    parse_vlm_content(&text)
}

/// 第二保障 OCR：openkodo deepseek-v4.1-flash-1214（经系统 curl 发 HTTPS，单次无上下文）
fn openkodo_ocr(mime: &str, img: &[u8]) -> Option<String> {
    let url = std::env::var("QWEN4CTL_OCR_OPENKODO_URL")
        .unwrap_or_else(|_| VLM_OPENKODO_URL.to_string());
    let key = std::env::var("QWEN4CTL_OCR_OPENKODO_KEY")
        .unwrap_or_else(|_| VLM_OPENKODO_KEY.to_string());
    if url.trim().is_empty() || key.trim().is_empty() {
        return None;
    }
    let model = std::env::var("QWEN4CTL_OCR_OPENKODO_MODEL")
        .unwrap_or_else(|_| VLM_OPENKODO_MODEL.to_string());
    let body = vlm_body(&model, mime, img);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = std::env::temp_dir().join(format!("qwen4_ocr_{}_{stamp}.json", std::process::id()));
    std::fs::write(&tmp, &body).ok()?;
    let out = Command::new("curl.exe")
        .args([
            "-sS",
            "--max-time",
            "120",
            "-H",
            &format!("Authorization: Bearer {key}"),
            "-H",
            "Content-Type: application/json",
            "--data-binary",
            &format!("@{}", tmp.to_string_lossy()),
            &url,
        ])
        .output();
    let _ = std::fs::remove_file(&tmp);
    let out = out.ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    parse_vlm_content(&text)
}

/// 视觉模型 OCR：单次请求，无上下文。环境变量 QWEN4CTL_OCR_PROVIDER=openkodo 可切到第二提供方优先；
/// 默认先试 QWEN4CTL_OCR_URL（未配置则不外发），失败后回退 Windows OCR
pub fn ocr_vlm(path: &Path) -> Option<String> {
    let img = std::fs::read(path).ok()?;
    let mime = image_mime(path).unwrap_or("image/png");
    let school = || -> Option<String> {
        let mut urls: Vec<String> = Vec::new();
        if let Ok(u) = std::env::var("QWEN4CTL_OCR_URL") {
            let u = u.trim().trim_end_matches('/').to_string();
            if !u.is_empty() {
                urls.push(u);
            }
        }
        urls.extend(VLM_URLS.iter().map(|s| s.to_string()));
        urls.into_iter().find_map(|u| vlm_ocr_at(&u, mime, &img))
    };
    let provider = std::env::var("QWEN4CTL_OCR_PROVIDER")
        .unwrap_or_default()
        .to_ascii_lowercase();
    if provider == "openkodo" {
        openkodo_ocr(mime, &img).or_else(school)
    } else {
        school().or_else(|| openkodo_ocr(mime, &img))
    }
}

static OCR_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 识别的三种结果：有文字、没有文字、识别失败（原因可见）
#[derive(Clone, Debug, PartialEq)]
pub enum OcrResult {
    Text(String),
    NoText,
    Failed(String),
}

/// 用系统内置 OCR 识别图片文字。
/// Ok(None) = 识别成功但图上没有文字；Err = 识别本身失败（引擎缺失、脚本被拦截……）。
/// 脚本和输出文件每次调用各用各的名字：并发识别多张图时不会互相覆盖。
fn ocr_win(path: &Path) -> Result<Option<String>, String> {
    let dir = std::env::temp_dir();
    let stamp = format!(
        "{}_{}",
        std::process::id(),
        OCR_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let script = dir.join(format!("qwen4ocr_{stamp}.ps1"));
    let out = dir.join(format!("qwen4ocr_{stamp}.txt"));
    std::fs::write(&script, OCR_PS).map_err(|e| format!("无法写入识别脚本：{e}"))?;
    let status = Command::new("powershell")
        .args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
            &script.to_string_lossy(),
            "-Path",
            &path.to_string_lossy(),
            "-Out",
            &out.to_string_lossy(),
        ])
        .output();
    let _ = std::fs::remove_file(&script);
    let ok = matches!(&status, Ok(o) if o.status.success());
    let text = std::fs::read_to_string(&out).unwrap_or_default();
    if !ok || text.trim().is_empty() {
        // 诊断信息：失败原因写到同目录，便于排查（OCR 引擎缺失 / 脚本被策略拦截等）
        let mut diag = String::new();
        match &status {
            Ok(o) => {
                diag.push_str(&format!("status={:?}\n", o.status.code()));
                diag.push_str(&String::from_utf8_lossy(&o.stderr));
                diag.push_str("\n--stdout--\n");
                diag.push_str(&String::from_utf8_lossy(&o.stdout));
            }
            Err(e) => diag.push_str(&format!("spawn error: {e}")),
        }
        diag.push_str(&format!("\nout_exists={}\n", out.exists()));
        let _ = std::fs::write(dir.join("qwen4ocr_last_err.txt"), diag);
    }
    let _ = std::fs::remove_file(&out);
    if !ok {
        let why = match &status {
            Ok(o) => {
                let err = String::from_utf8_lossy(&o.stderr);
                let first = err.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
                format!("识别进程退出码 {:?}{}", o.status.code(), if first.is_empty() { String::new() } else { format!("：{}", first.chars().take(120).collect::<String>()) })
            }
            Err(e) => format!("无法启动识别进程：{e}"),
        };
        return Err(why);
    }
    let t = text.trim().to_string();
    Ok(if t.is_empty() { None } else { Some(t) })
}

/// OCR 入口：优先学校 Qwen3-VL-32B 视觉模型，失败回退 Windows 内置 OCR。
/// 隔离候选不外发：只用本机 Windows OCR。
pub fn ocr_outcome(path: &Path) -> OcrResult {
    let local = || match ocr_win(path) {
        Ok(Some(t)) => OcrResult::Text(t),
        Ok(None) => OcrResult::NoText,
        Err(e) => OcrResult::Failed(e),
    };
    if crate::isolated_enabled() {
        return local();
    }
    match ocr_vlm(path) {
        Some(t) if !t.trim().is_empty() => OcrResult::Text(t),
        _ => local(),
    }
}

/// OCR 入口（命令行用）：有文字返回 Some，没有文字或识别失败返回 None
pub fn ocr(path: &Path) -> Option<String> {
    match ocr_outcome(path) {
        OcrResult::Text(t) => Some(t),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// 截图覆盖层（QQ / WorkBuddy 风格）：框选后直接标注，再确认保存/复制
// ---------------------------------------------------------------------------

const DT_TOP: u32 = 0x0000;
const DT_LEFT: u32 = 0x0000;
const DT_SINGLELINE: u32 = 0x0020;
const DT_NOPREFIX: u32 = 0x0800;
const ANTIALIASED_QUALITY: u32 = 4;
const DEFAULT_CHARSET: u32 = 1;
const SHAPE_RED: [u8; 3] = [0xFF, 0x4D, 0x4F];
const SHAPE_RED_UI: egui::Color32 = egui::Color32::from_rgb(0xFF, 0x4D, 0x4F);

#[link(name = "gdi32")]
extern "system" {
    fn CreateFontW(
        height: i32,
        width: i32,
        escapement: i32,
        orientation: i32,
        weight: i32,
        italic: u32,
        underline: u32,
        strike_out: u32,
        charset: u32,
        out_precision: u32,
        clip_precision: u32,
        quality: u32,
        pitch_and_family: u32,
        face: *const u16,
    ) -> Hgdiobj;
    fn SetTextColor(hdc: Hdc, color: u32) -> u32;
    fn SetBkMode(hdc: Hdc, mode: i32) -> i32;
    fn DrawTextW(hdc: Hdc, text: *const u16, count: i32, rect: *mut Rect32, format: u32) -> i32;
}

#[derive(Clone, Copy, PartialEq)]
enum Tool {
    Select,
    Rect,
    Arrow,
    Pen,
    Mosaic,
    Text,
}

#[derive(Clone)]
enum Shape {
    Rect { a: egui::Pos2, b: egui::Pos2 },
    Arrow { a: egui::Pos2, b: egui::Pos2 },
    Pen { pts: Vec<egui::Pos2> },
    Mosaic { a: egui::Pos2, b: egui::Pos2 },
    Text { pos: egui::Pos2, text: String, size: f32 },
}

#[derive(Clone, Copy, PartialEq)]
enum Handle {
    Nw,
    N,
    Ne,
    E,
    Se,
    S,
    Sw,
    W,
}

#[derive(Clone, Copy, PartialEq)]
enum DragMode {
    New,
    Move,
    Resize(Handle),
    Draw,
}

#[derive(Clone, Copy)]
struct Drag {
    mode: DragMode,
    start_screen: egui::Pos2,
    start_img: egui::Pos2,
    orig_sel: [f32; 4],
}

/// 覆盖层：显示整屏快照，框选/窗口选择，支持矩形/箭头/画笔/文字/马赛克标注
struct Overlay {
    shot: Shot,
    tex: egui::TextureHandle,
    windows: Vec<[i32; 4]>,
    window_mode: bool,
    out: PathBuf,
    first: bool,
    // 选区与标注坐标均为图片物理像素
    sel: Option<[f32; 4]>,
    drag: Option<Drag>,
    tool: Tool,
    shapes: Vec<Shape>,
    active_shape: Option<Shape>,
    /// 文字输入：(图片坐标, 内容, 是否请求焦点)
    text_edit: Option<(egui::Pos2, String, bool)>,
    toolbar_rect: Option<egui::Rect>,
    text_edit_rect: Option<egui::Rect>,
    hover_win: Option<[i32; 4]>,
}

impl Overlay {
    fn to_screen(&self, full: egui::Rect, p: egui::Pos2) -> egui::Pos2 {
        let sx = full.width() / self.shot.w.max(1) as f32;
        let sy = full.height() / self.shot.h.max(1) as f32;
        egui::pos2(full.left() + p.x * sx, full.top() + p.y * sy)
    }

    fn screen_to_img(&self, full: egui::Rect, p: egui::Pos2) -> egui::Pos2 {
        let u = ((p.x - full.left()) / full.width().max(1.0)).clamp(0.0, 1.0);
        let v = ((p.y - full.top()) / full.height().max(1.0)).clamp(0.0, 1.0);
        egui::pos2(u * self.shot.w as f32, v * self.shot.h as f32)
    }

    fn img_delta_to_screen(&self, full: egui::Rect, d: egui::Vec2) -> egui::Vec2 {
        let sx = full.width() / self.shot.w.max(1) as f32;
        let sy = full.height() / self.shot.h.max(1) as f32;
        egui::vec2(d.x * sx, d.y * sy)
    }

    fn screen_delta_to_img(&self, full: egui::Rect, d: egui::Vec2) -> egui::Vec2 {
        let sx = self.shot.w as f32 / full.width().max(1.0);
        let sy = self.shot.h as f32 / full.height().max(1.0);
        egui::vec2(d.x * sx, d.y * sy)
    }

    fn sel_screen(&self, full: egui::Rect, s: [f32; 4]) -> egui::Rect {
        let a = self.to_screen(full, egui::pos2(s[0], s[1]));
        let b = self.to_screen(full, egui::pos2(s[0] + s[2], s[1] + s[3]));
        egui::Rect::from_min_max(a, b)
    }

    fn img_to_screen_rect(&self, full: egui::Rect, x: f32, y: f32, w: f32, h: f32) -> egui::Rect {
        let a = self.to_screen(full, egui::pos2(x, y));
        let b = self.to_screen(full, egui::pos2(x + w, y + h));
        egui::Rect::from_min_max(a, b)
    }

    fn norm_drag_sel(&self, a: egui::Pos2, b: egui::Pos2) -> [f32; 4] {
        let x0 = a.x.min(b.x).clamp(0.0, self.shot.w as f32);
        let y0 = a.y.min(b.y).clamp(0.0, self.shot.h as f32);
        let x1 = a.x.max(b.x).clamp(0.0, self.shot.w as f32);
        let y1 = a.y.max(b.y).clamp(0.0, self.shot.h as f32);
        [x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0)]
    }

    fn move_sel(&self, orig: [f32; 4], d: egui::Vec2) -> [f32; 4] {
        let x = (orig[0] + d.x).clamp(0.0, (self.shot.w as f32 - orig[2]).max(0.0));
        let y = (orig[1] + d.y).clamp(0.0, (self.shot.h as f32 - orig[3]).max(0.0));
        [x, y, orig[2], orig[3]]
    }

    fn resize_sel(&self, orig: [f32; 4], h: Handle, d: egui::Vec2) -> [f32; 4] {
        let maxw = self.shot.w as f32;
        let maxh = self.shot.h as f32;
        let mut l = orig[0];
        let mut t = orig[1];
        let mut r = orig[0] + orig[2];
        let mut b = orig[1] + orig[3];
        match h {
            Handle::Nw => { l += d.x; t += d.y; }
            Handle::N => { t += d.y; }
            Handle::Ne => { r += d.x; t += d.y; }
            Handle::E => { r += d.x; }
            Handle::Se => { r += d.x; b += d.y; }
            Handle::S => { b += d.y; }
            Handle::Sw => { l += d.x; b += d.y; }
            Handle::W => { l += d.x; }
        }
        l = l.clamp(0.0, maxw);
        r = r.clamp(0.0, maxw);
        t = t.clamp(0.0, maxh);
        b = b.clamp(0.0, maxh);
        let x0 = l.min(r);
        let y0 = t.min(b);
        let w = (r - l).abs().max(2.0).min(maxw - x0);
        let hh = (b - t).abs().max(2.0).min(maxh - y0);
        [x0, y0, w, hh]
    }

    fn handles_for(rect: egui::Rect) -> [(Handle, egui::Pos2); 8] {
        let c = rect.center();
        [
            (Handle::Nw, rect.left_top()),
            (Handle::N, egui::pos2(c.x, rect.top())),
            (Handle::Ne, rect.right_top()),
            (Handle::E, egui::pos2(rect.right(), c.y)),
            (Handle::Se, rect.right_bottom()),
            (Handle::S, egui::pos2(c.x, rect.bottom())),
            (Handle::Sw, rect.left_bottom()),
            (Handle::W, egui::pos2(rect.left(), c.y)),
        ]
    }

    fn hit_handle(rect: egui::Rect, pos: egui::Pos2) -> Option<Handle> {
        for (h, p) in Self::handles_for(rect) {
            if (p - pos).length() <= 8.0 {
                return Some(h);
            }
        }
        None
    }

    fn handle_cursor(h: Handle) -> egui::CursorIcon {
        match h {
            Handle::Nw | Handle::Se => egui::CursorIcon::ResizeNwSe,
            Handle::Ne | Handle::Sw => egui::CursorIcon::ResizeNeSw,
            Handle::N | Handle::S => egui::CursorIcon::ResizeVertical,
            Handle::E | Handle::W => egui::CursorIcon::ResizeHorizontal,
        }
    }

    fn text_size(&self) -> f32 {
        (self.shot.w as f32 / 1920.0 * 22.0).clamp(16.0, 56.0)
    }

    fn commit_text(&mut self) {
        if let Some((pos, text, _)) = self.text_edit.take() {
            let t = text.trim().to_string();
            if !t.is_empty() {
                let size = self.text_size();
                self.shapes.push(Shape::Text { pos, text: t, size });
            }
        }
    }

    fn finish_sel(&mut self, ctx: &egui::Context) {
        let Some(s) = self.sel else { return };
        let x = s[0].round().clamp(0.0, self.shot.w as f32 - 1.0) as u32;
        let y = s[1].round().clamp(0.0, self.shot.h as f32 - 1.0) as u32;
        let w = (s[2].round() as u32).max(1).min(self.shot.w - x);
        let h = (s[3].round() as u32).max(1).min(self.shot.h - y);
        let mut part = crop(&self.shot, x, y, w, h);
        apply_shapes(&mut part, &self.shapes, s[0].round(), s[1].round());
        copy_to_clipboard(&part);
        if save_png(&self.out, &part).is_ok() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn paint_shape(&self, painter: &egui::Painter, full: egui::Rect, sh: &Shape) {
        let red = SHAPE_RED_UI;
        let stroke = egui::Stroke::new(2.2, red);
        match sh {
            Shape::Rect { a, b } => {
                let r = egui::Rect::from_two_pos(self.to_screen(full, *a), self.to_screen(full, *b));
                painter.rect_stroke(r, 1.0, stroke);
            }
            Shape::Arrow { a, b } => {
                let sa = self.to_screen(full, *a);
                let sb = self.to_screen(full, *b);
                painter.line_segment([sa, sb], stroke);
                if let Some((w1, w2)) = arrow_wings(sa, sb) {
                    painter.line_segment([sb, w1], stroke);
                    painter.line_segment([sb, w2], stroke);
                }
            }
            Shape::Pen { pts } => {
                if pts.len() >= 2 {
                    let sp: Vec<egui::Pos2> = pts.iter().map(|p| self.to_screen(full, *p)).collect();
                    painter.add(egui::Shape::line(sp, stroke));
                }
            }
            Shape::Mosaic { a, b } => {
                let r = egui::Rect::from_two_pos(self.to_screen(full, *a), self.to_screen(full, *b));
                let r = r.intersect(full);
                if r.width() > 1.0 && r.height() > 1.0 {
                    let block = 12.0;
                    let mut by = r.top();
                    let mut row = 0;
                    while by < r.bottom() && row < 90 {
                        let mut bx = r.left();
                        let mut col = 0;
                        while bx < r.right() && col < 140 {
                            let cell = egui::Rect::from_min_max(
                                egui::pos2(bx, by),
                                egui::pos2((bx + block).min(r.right()), (by + block).min(r.bottom())),
                            );
                            let a = if (row + col) % 2 == 0 { 95 } else { 55 };
                            painter.rect_filled(cell, 0.0, egui::Color32::from_rgba_unmultiplied(190, 190, 190, a));
                            bx += block;
                            col += 1;
                        }
                        by += block;
                        row += 1;
                    }
                    painter.rect_stroke(r, 0.0, egui::Stroke::new(1.0, egui::Color32::from_white_alpha(110)));
                }
            }
            Shape::Text { pos, text, size } => {
                let sp = self.to_screen(full, *pos);
                let scale = full.width() / self.shot.w.max(1) as f32;
                painter.text(
                    sp,
                    egui::Align2::LEFT_TOP,
                    text,
                    egui::FontId::new((*size * scale).max(10.0), egui::FontFamily::Proportional),
                    red,
                );
            }
        }
    }

    fn update_window(&mut self, ctx: &egui::Context) {
        let full = ctx.screen_rect();
        let painter = ctx.layer_painter(egui::LayerId::background());
        painter.rect_filled(full, 0.0, egui::Color32::from_rgb(0x0B, 0x0C, 0x10));
        painter.image(
            self.tex.id(),
            full,
            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
            egui::Color32::WHITE,
        );
        painter.rect_filled(full, 0.0, egui::Color32::from_black_alpha(120));
        let pointer = ctx.input(|i| i.pointer.clone());
        let pos = pointer.hover_pos().unwrap_or(full.center());
        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
        let img = self.screen_to_img(full, pos);
        let hit = self
            .windows
            .iter()
            .find(|w| {
                img.x >= w[0] as f32
                    && img.y >= w[1] as f32
                    && img.x <= (w[0] + w[2]) as f32
                    && img.y <= (w[1] + w[3]) as f32
            })
            .copied();
        self.hover_win = hit;
        if let Some(w) = hit {
            let r = self.img_to_screen_rect(full, w[0] as f32, w[1] as f32, w[2] as f32, w[3] as f32).intersect(full);
            let x0 = w[0].max(0) as f32;
            let y0 = w[1].max(0) as f32;
            let x1 = (w[0] + w[2]).min(self.shot.w as i32) as f32;
            let y1 = (w[1] + w[3]).min(self.shot.h as i32) as f32;
            let uv = egui::Rect::from_min_max(
                egui::pos2(x0 / self.shot.w as f32, y0 / self.shot.h as f32),
                egui::pos2(x1 / self.shot.w as f32, y1 / self.shot.h as f32),
            );
            painter.image(self.tex.id(), r, uv, egui::Color32::WHITE);
            let accent = egui::Color32::from_rgb(0x8B, 0x7C, 0xF6);
            painter.rect_stroke(r, 4.0, egui::Stroke::new(2.0, accent));
            let label = format!("{} × {}", w[2], w[3]);
            draw_tag(&painter, full, r.left_top() + egui::vec2(0.0, -28.0), &label);
        }
        if pointer.any_pressed() && hit.is_some() {
            let w = hit.unwrap();
            let x = w[0].max(0) as u32;
            let y = w[1].max(0) as u32;
            let ww = (w[2].max(1) as u32).min(self.shot.w.saturating_sub(x));
            let hh = (w[3].max(1) as u32).min(self.shot.h.saturating_sub(y));
            let part = crop(&self.shot, x, y, ww, hh);
            copy_to_clipboard(&part);
            if save_png(&self.out, &part).is_ok() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            return;
        }
        draw_hint(&painter, full, "点击要截取的窗口 · Esc 取消");
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }
}

fn arrow_wings(a: egui::Pos2, b: egui::Pos2) -> Option<(egui::Pos2, egui::Pos2)> {
    let v = b - a;
    let len = v.length();
    if len < 2.0 {
        return None;
    }
    let dir = v / len;
    let perp = egui::vec2(-dir.y, dir.x);
    let head = (len * 0.28).clamp(8.0, 18.0);
    let base = b - dir * head;
    Some((base + perp * head * 0.45, base - perp * head * 0.45))
}

fn draw_tag(painter: &egui::Painter, full: egui::Rect, at: egui::Pos2, label: &str) {
    let font = egui::FontId::new(12.5, egui::FontFamily::Proportional);
    let tw = painter.layout_no_wrap(label.to_string(), font.clone(), egui::Color32::WHITE).rect.width();
    let bw = tw + 18.0;
    let bh = 24.0;
    let bx = at.x.clamp(full.left() + 4.0, (full.right() - bw - 4.0).max(full.left() + 4.0));
    let by = if at.y < full.top() + 4.0 { at.y + 30.0 } else { at.y };
    let brect = egui::Rect::from_min_size(egui::pos2(bx, by), egui::vec2(bw, bh));
    painter.rect_filled(brect, 7.0, egui::Color32::from_rgba_unmultiplied(0x14, 0x15, 0x1C, 235));
    painter.rect_stroke(brect, 7.0, egui::Stroke::new(1.0, egui::Color32::from_rgba_unmultiplied(0x8B, 0x7C, 0xF6, 160)));
    painter.text(brect.center(), egui::Align2::CENTER_CENTER, label, font, egui::Color32::WHITE);
}

fn draw_hint(painter: &egui::Painter, full: egui::Rect, hint: &str) {
    let hfont = egui::FontId::new(13.0, egui::FontFamily::Proportional);
    let hw = painter.layout_no_wrap(hint.to_string(), hfont.clone(), egui::Color32::WHITE).rect.width() + 28.0;
    let hrect = egui::Rect::from_min_size(
        egui::pos2(full.center().x - hw * 0.5, full.top() + 18.0),
        egui::vec2(hw, 30.0),
    );
    painter.rect_filled(hrect, 9.0, egui::Color32::from_rgba_unmultiplied(0x14, 0x15, 0x1C, 235));
    painter.rect_stroke(hrect, 9.0, egui::Stroke::new(1.0, egui::Color32::from_rgba_unmultiplied(0xFF, 0xFF, 0xFF, 40)));
    painter.text(hrect.center(), egui::Align2::CENTER_CENTER, hint, hfont, egui::Color32::WHITE);
}

/// 工具栏按钮（自绘，尺寸固定）
fn tb_btn(ui: &mut egui::Ui, label: &str, active: bool, primary: bool, enabled: bool, width: f32) -> bool {
    let sense = if enabled { egui::Sense::click() } else { egui::Sense::hover() };
    let (r, resp) = ui.allocate_exact_size(egui::vec2(width, 28.0), sense);
    let p = ui.painter().clone();
    let hovered = enabled && resp.hovered();
    let (bg, fg) = if !enabled {
        (egui::Color32::TRANSPARENT, egui::Color32::from_rgb(0x55, 0x5B, 0x68))
    } else if primary {
        if hovered {
            (egui::Color32::from_rgb(0x8B, 0x7C, 0xF6), egui::Color32::WHITE)
        } else {
            (egui::Color32::from_rgb(0x6F, 0x60, 0xE8), egui::Color32::WHITE)
        }
    } else if active {
        (egui::Color32::from_rgba_unmultiplied(0x8B, 0x7C, 0xF6, 70), egui::Color32::WHITE)
    } else if hovered {
        (egui::Color32::from_rgb(0x2A, 0x30, 0x40), egui::Color32::WHITE)
    } else {
        (egui::Color32::TRANSPARENT, egui::Color32::from_rgb(0xD0, 0xD4, 0xDE))
    };
    p.rect_filled(r, egui::Rounding::same(6.0), bg);
    p.text(
        r.center(),
        egui::Align2::CENTER_CENTER,
        label,
        egui::FontId::new(12.0, egui::FontFamily::Proportional),
        fg,
    );
    enabled && resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

impl eframe::App for Overlay {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.first {
            self.first = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            focus_overlay();
        }
        if self.window_mode {
            self.update_window(ctx);
            return;
        }
        let full = ctx.screen_rect();
        let painter = ctx.layer_painter(egui::LayerId::background());
        painter.rect_filled(full, 0.0, egui::Color32::from_rgb(0x0B, 0x0C, 0x10));
        painter.image(
            self.tex.id(),
            full,
            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
            egui::Color32::WHITE,
        );
        painter.rect_filled(full, 0.0, egui::Color32::from_black_alpha(115));

        let pointer = ctx.input(|i| i.pointer.clone());
        let pos = pointer.hover_pos().unwrap_or(full.center());
        let (esc, enter, key_z, ctrl, right_click) = ctx.input(|i| {
            (
                i.key_pressed(egui::Key::Escape),
                i.key_pressed(egui::Key::Enter),
                i.key_pressed(egui::Key::Z),
                i.modifiers.ctrl,
                i.pointer.button_clicked(egui::PointerButton::Secondary),
            )
        });
        if self.text_edit.is_none() {
            if esc || right_click {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                return;
            }
            if enter && self.sel.is_some() {
                self.commit_text();
                self.finish_sel(ctx);
                return;
            }
            if ctrl && key_z {
                self.shapes.pop();
            }
        }

        // ---- 文字输入框 ----
        let mut skip_pointer = false;
        self.text_edit_rect = None;
        if let Some((pos_img, mut text, mut focus)) = self.text_edit.take() {
            let sp = self.to_screen(full, pos_img);
            let area = egui::Area::new(egui::Id::new("shot_text_edit"))
                .order(egui::Order::Foreground)
                .fixed_pos(sp + egui::vec2(0.0, -6.0))
                .show(ctx, |ui| {
                    egui::Frame::none()
                        .fill(egui::Color32::from_rgba_unmultiplied(0x14, 0x15, 0x1C, 245))
                        .stroke(egui::Stroke::new(1.0, SHAPE_RED_UI))
                        .rounding(egui::Rounding::same(6.0))
                        .inner_margin(egui::Margin::symmetric(8.0, 6.0))
                        .show(ui, |ui| {
                            let resp = ui.add(
                                egui::TextEdit::singleline(&mut text)
                                    .desired_width(210.0)
                                    .frame(false)
                                    .text_color(egui::Color32::WHITE)
                                    .font(egui::FontId::new(15.0, egui::FontFamily::Proportional))
                                    .hint_text("输入标注文字，Enter 确认"),
                            );
                            if focus {
                                resp.request_focus();
                                focus = false;
                            }
                        });
                });
            let tr = area.response.rect;
            self.text_edit_rect = Some(tr);
            let clicked_out = pointer.any_click()
                && pointer
                    .interact_pos()
                    .map(|p| !tr.contains(p) && !self.toolbar_rect.map(|r| r.contains(p)).unwrap_or(false))
                    .unwrap_or(false);
            if esc {
                // 取消本次文字输入
            } else if enter || (clicked_out && !text.trim().is_empty()) {
                let t = text.trim().to_string();
                if !t.is_empty() {
                    let size = self.text_size();
                    self.shapes.push(Shape::Text { pos: pos_img, text: t, size });
                }
                skip_pointer = true;
            } else {
                self.text_edit = Some((pos_img, text, focus));
            }
        }

        // ---- 工具栏（选区出现后固定在底部居中） ----
        let mut pick_tool: Option<Tool> = None;
        let mut do_undo = false;
        let mut do_cancel = false;
        let mut do_confirm = false;
        self.toolbar_rect = None;
        if let Some(sel) = self.sel {
            if sel[2] > 2.0 && sel[3] > 2.0 {
                let dims = format!("{} × {}", sel[2].round() as i32, sel[3].round() as i32);
                let cur_tool = self.tool;
                let can_undo = !self.shapes.is_empty();
                let area = egui::Area::new(egui::Id::new("shot_toolbar"))
                    .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -22.0))
                    .order(egui::Order::Foreground)
                    .show(ctx, |ui| {
                        egui::Frame::none()
                            .fill(egui::Color32::from_rgba_unmultiplied(0x14, 0x15, 0x1C, 242))
                            .stroke(egui::Stroke::new(1.0, egui::Color32::from_rgba_unmultiplied(0xFF, 0xFF, 0xFF, 35)))
                            .rounding(egui::Rounding::same(12.0))
                            .inner_margin(egui::Margin::symmetric(10.0, 7.0))
                            .shadow(egui::epaint::Shadow {
                                offset: egui::vec2(0.0, 4.0),
                                blur: 18.0,
                                spread: 0.0,
                                color: egui::Color32::from_black_alpha(90),
                            })
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 5.0;
                                    let tools: [(&str, Tool); 6] = [
                                        ("选择", Tool::Select),
                                        ("矩形", Tool::Rect),
                                        ("箭头", Tool::Arrow),
                                        ("画笔", Tool::Pen),
                                        ("文字", Tool::Text),
                                        ("马赛克", Tool::Mosaic),
                                    ];
                                    for (name, t) in tools {
                                        if tb_btn(ui, name, cur_tool == t, false, true, if name.len() > 2 { 48.0 } else { 40.0 }) {
                                            pick_tool = Some(t);
                                        }
                                    }
                                    ui.add_space(4.0);
                                    if tb_btn(ui, "撤销", false, false, can_undo, 40.0) {
                                        do_undo = true;
                                    }
                                    ui.add_space(4.0);
                                    ui.label(
                                        egui::RichText::new(&dims)
                                            .size(11.5)
                                            .color(egui::Color32::from_rgb(0xA8, 0xAE, 0xBB)),
                                    );
                                    ui.add_space(4.0);
                                    if tb_btn(ui, "取消", false, false, true, 40.0) {
                                        do_cancel = true;
                                    }
                                    if tb_btn(ui, "完成", false, true, true, 48.0) {
                                        do_confirm = true;
                                    }
                                });
                            });
                    });
                self.toolbar_rect = Some(area.response.rect);
            }
        }
        if let Some(t) = pick_tool {
            self.commit_text();
            self.tool = t;
        }
        if do_undo {
            self.commit_text();
            self.shapes.pop();
        }
        if do_cancel {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        if do_confirm {
            self.commit_text();
            self.finish_sel(ctx);
            return;
        }

        let over_ui = self.toolbar_rect.map(|r| r.contains(pos)).unwrap_or(false)
            || self.text_edit_rect.map(|r| r.contains(pos)).unwrap_or(false);

        // ---- 指针交互：框选 / 移动 / 缩放 / 标注 ----
        if !skip_pointer && !over_ui {
            if pointer.primary_pressed() {
                let img = self.screen_to_img(full, pos);
                let existing = self.sel.map(|s| (s, self.sel_screen(full, s)));
                let mut start_new = existing.is_none();
                if self.tool == Tool::Select {
                    if let Some((orig, sr)) = existing {
                        if let Some(h) = Self::hit_handle(sr, pos) {
                            self.drag = Some(Drag { mode: DragMode::Resize(h), start_screen: pos, start_img: img, orig_sel: orig });
                            start_new = false;
                        } else if sr.contains(pos) {
                            self.drag = Some(Drag { mode: DragMode::Move, start_screen: pos, start_img: img, orig_sel: orig });
                            start_new = false;
                        }
                    }
                } else if let Some((orig, sr)) = existing {
                    if sr.contains(pos) {
                        match self.tool {
                            Tool::Rect => self.active_shape = Some(Shape::Rect { a: img, b: img }),
                            Tool::Arrow => self.active_shape = Some(Shape::Arrow { a: img, b: img }),
                            Tool::Mosaic => self.active_shape = Some(Shape::Mosaic { a: img, b: img }),
                            Tool::Pen => self.active_shape = Some(Shape::Pen { pts: vec![img] }),
                            Tool::Text => {
                                self.commit_text();
                                self.text_edit = Some((img, String::new(), true));
                            }
                            Tool::Select => {}
                        }
                        if self.active_shape.is_some() {
                            self.drag = Some(Drag { mode: DragMode::Draw, start_screen: pos, start_img: img, orig_sel: orig });
                        }
                        start_new = false;
                    } else {
                        // 在选区外按下：重新框选，工具回到选择
                        self.tool = Tool::Select;
                    }
                }
                if start_new {
                    self.commit_text();
                    self.shapes.clear();
                    self.active_shape = None;
                    self.sel = Some([img.x, img.y, 0.0, 0.0]);
                    self.drag = Some(Drag { mode: DragMode::New, start_screen: pos, start_img: img, orig_sel: [img.x, img.y, 0.0, 0.0] });
                }
            } else if pointer.primary_down() {
                if let Some(d) = self.drag {
                    let img = self.screen_to_img(full, pos);
                    match d.mode {
                        DragMode::New => {
                            self.sel = Some(self.norm_drag_sel(d.start_img, img));
                        }
                        DragMode::Move => {
                            let delta = self.screen_delta_to_img(full, pos - d.start_screen);
                            self.sel = Some(self.move_sel(d.orig_sel, delta));
                        }
                        DragMode::Resize(h) => {
                            let delta = self.screen_delta_to_img(full, pos - d.start_screen);
                            self.sel = Some(self.resize_sel(d.orig_sel, h, delta));
                        }
                        DragMode::Draw => match (&mut self.active_shape, self.tool) {
                            (Some(Shape::Rect { b, .. }), Tool::Rect) => *b = img,
                            (Some(Shape::Arrow { b, .. }), Tool::Arrow) => *b = img,
                            (Some(Shape::Mosaic { b, .. }), Tool::Mosaic) => *b = img,
                            (Some(Shape::Pen { pts }), Tool::Pen) => {
                                if pts.last().map(|p| (*p - img).length() > 0.6).unwrap_or(true) {
                                    pts.push(img);
                                }
                            }
                            _ => {}
                        },
                    }
                }
            } else if pointer.primary_released() {
                if let Some(d) = self.drag.take() {
                    if d.mode == DragMode::Draw {
                        if let Some(sh) = self.active_shape.take() {
                            let ok = match &sh {
                                Shape::Rect { a, b } | Shape::Mosaic { a, b } => (a.x - b.x).abs() >= 4.0 && (a.y - b.y).abs() >= 4.0,
                                Shape::Arrow { a, b } => (a.x - b.x).abs() >= 6.0 || (a.y - b.y).abs() >= 6.0,
                                Shape::Pen { pts } => pts.len() >= 2,
                                Shape::Text { .. } => true,
                            };
                            if ok {
                                self.shapes.push(sh);
                            }
                        }
                    } else if let Some(mut s) = self.sel {
                        if s[2] < 4.0 || s[3] < 4.0 {
                            self.sel = None;
                            self.shapes.clear();
                        } else {
                            s[0] = s[0].clamp(0.0, (self.shot.w as f32 - s[2]).max(0.0));
                            s[1] = s[1].clamp(0.0, (self.shot.h as f32 - s[3]).max(0.0));
                            self.sel = Some(s);
                        }
                    }
                }
            }
        }

        // ---- 光标 ----
        if !over_ui {
            if self.tool == Tool::Select {
                if let Some(s) = self.sel {
                    let sr = self.sel_screen(full, s);
                    if let Some(h) = Self::hit_handle(sr, pos) {
                        ctx.set_cursor_icon(Self::handle_cursor(h));
                    } else if sr.contains(pos) {
                        ctx.set_cursor_icon(egui::CursorIcon::Move);
                    } else {
                        ctx.set_cursor_icon(egui::CursorIcon::Crosshair);
                    }
                } else {
                    ctx.set_cursor_icon(egui::CursorIcon::Crosshair);
                }
            } else {
                ctx.set_cursor_icon(egui::CursorIcon::Crosshair);
            }
        }

        // ---- 绘制选区与标注 ----
        if let Some(s) = self.sel {
            if s[2] > 0.5 && s[3] > 0.5 {
                let r = self.sel_screen(full, s);
                let uv = egui::Rect::from_min_max(
                    egui::pos2(s[0] / self.shot.w as f32, s[1] / self.shot.h as f32),
                    egui::pos2((s[0] + s[2]) / self.shot.w as f32, (s[1] + s[3]) / self.shot.h as f32),
                );
                painter.image(self.tex.id(), r, uv, egui::Color32::WHITE);
                let clipped = painter.with_clip_rect(r.intersect(full));
                for sh in &self.shapes {
                    self.paint_shape(&clipped, full, sh);
                }
                if let Some(sh) = &self.active_shape {
                    self.paint_shape(&clipped, full, sh);
                }
                let accent = egui::Color32::from_rgb(0x8B, 0x7C, 0xF6);
                painter.rect_stroke(r.expand(1.0), 2.0, egui::Stroke::new(1.0, egui::Color32::from_black_alpha(140)));
                painter.rect_stroke(r, 2.0, egui::Stroke::new(2.0, accent));
                for (_, hp) in Self::handles_for(r) {
                    let hr = egui::Rect::from_center_size(hp, egui::vec2(9.0, 9.0));
                    painter.rect_filled(hr, 2.0, egui::Color32::WHITE);
                    painter.rect_stroke(hr, 2.0, egui::Stroke::new(1.5, accent));
                }
                let label = format!("{} × {}", s[2].round() as i32, s[3].round() as i32);
                draw_tag(&painter, full, r.left_top() + egui::vec2(0.0, -30.0), &label);
            }
        }

        let hint = if self.text_edit.is_some() {
            "输入文字 · Enter 确认 · Esc 取消"
        } else if self.sel.is_some() {
            "拖拽边角调整选区 · 选择工具标注 · Enter 完成 · Esc 取消"
        } else {
            "拖拽框选区域 · 右键/Esc 取消"
        };
        draw_hint(&painter, full, hint);
    }
}

// ---------------------------------------------------------------------------
// 标注栅格化（确认时写入真实像素）
// ---------------------------------------------------------------------------

fn blend_px(buf: &mut [u8], w: u32, h: u32, x: i32, y: i32, color: [u8; 3], alpha: f32) {
    if x < 0 || y < 0 || x >= w as i32 || y >= h as i32 {
        return;
    }
    let a = alpha.clamp(0.0, 1.0);
    if a <= 0.0 {
        return;
    }
    let idx = ((y as u32 * w + x as u32) * 4) as usize;
    if idx + 3 >= buf.len() {
        return;
    }
    let inv = 1.0 - a;
    buf[idx] = (buf[idx] as f32 * inv + color[0] as f32 * a).round().clamp(0.0, 255.0) as u8;
    buf[idx + 1] = (buf[idx + 1] as f32 * inv + color[1] as f32 * a).round().clamp(0.0, 255.0) as u8;
    buf[idx + 2] = (buf[idx + 2] as f32 * inv + color[2] as f32 * a).round().clamp(0.0, 255.0) as u8;
    buf[idx + 3] = 255;
}

fn dist_seg(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let vx = bx - ax;
    let vy = by - ay;
    let len2 = vx * vx + vy * vy;
    if len2 <= 0.0001 {
        return ((px - ax).powi(2) + (py - ay).powi(2)).sqrt();
    }
    let t = (((px - ax) * vx + (py - ay) * vy) / len2).clamp(0.0, 1.0);
    let cx = ax + vx * t;
    let cy = ay + vy * t;
    ((px - cx).powi(2) + (py - cy).powi(2)).sqrt()
}

fn draw_line_px(buf: &mut [u8], w: u32, h: u32, a: egui::Pos2, b: egui::Pos2, thickness: f32, color: [u8; 3]) {
    let r = thickness * 0.5;
    let minx = (a.x.min(b.x) - r - 1.0).floor() as i32;
    let maxx = (a.x.max(b.x) + r + 1.0).ceil() as i32;
    let miny = (a.y.min(b.y) - r - 1.0).floor() as i32;
    let maxy = (a.y.max(b.y) + r + 1.0).ceil() as i32;
    for y in miny..=maxy {
        for x in minx..=maxx {
            let d = dist_seg(x as f32 + 0.5, y as f32 + 0.5, a.x, a.y, b.x, b.y);
            if d <= r + 0.5 {
                let alpha = (r + 0.5 - d).clamp(0.0, 1.0);
                blend_px(buf, w, h, x, y, color, alpha);
            }
        }
    }
}

fn draw_arrow_px(buf: &mut [u8], w: u32, h: u32, a: egui::Pos2, b: egui::Pos2, thickness: f32, color: [u8; 3]) {
    draw_line_px(buf, w, h, a, b, thickness, color);
    let v = b - a;
    let len = v.length();
    if len < 2.0 {
        return;
    }
    let dir = v / len;
    let perp = egui::vec2(-dir.y, dir.x);
    let head = (len * 0.25).clamp(14.0, 30.0).min(len * 0.7);
    let base = b - dir * head;
    draw_line_px(buf, w, h, b, base + perp * head * 0.5, thickness, color);
    draw_line_px(buf, w, h, b, base - perp * head * 0.5, thickness, color);
}

/// 用 GDI 将文字渲染到临时 DIB，再按覆盖率混合进 RGBA 位图（支持中文）
fn draw_text_px(buf: &mut [u8], w: u32, h: u32, x: f32, y: f32, text: &str, size: f32, color: [u8; 3]) {
    if text.is_empty() || w == 0 || h == 0 {
        return;
    }
    let x0 = x.max(0.0).round() as i32;
    let y0 = y.max(0.0).round() as i32;
    if x0 >= w as i32 || y0 >= h as i32 {
        return;
    }
    let avail = (w as i32 - x0).clamp(8, 4096);
    let tw = (avail + 32).min(4096);
    let th = (size * 1.9 + 14.0).max(28.0).min(512.0) as i32;
    unsafe {
        let dc = CreateCompatibleDC(std::ptr::null_mut());
        if dc.is_null() {
            return;
        }
        let bmi = BitmapInfo {
            header: BitmapInfoHeader {
                bi_size: std::mem::size_of::<BitmapInfoHeader>() as u32,
                bi_width: tw,
                bi_height: -th,
                bi_planes: 1,
                bi_bit_count: 32,
                bi_compression: 0,
                bi_size_image: 0,
                bi_x_pels_per_meter: 0,
                bi_y_pels_per_meter: 0,
                bi_clr_used: 0,
                bi_clr_important: 0,
            },
            colors: [0; 3],
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let hbmp = CreateDIBSection(dc, &bmi, 0, &mut bits, std::ptr::null_mut(), 0);
        if hbmp.is_null() || bits.is_null() {
            DeleteDC(dc);
            return;
        }
        let old = SelectObject(dc, hbmp);
        let face: Vec<u16> = "Microsoft YaHei UI".encode_utf16().chain(std::iter::once(0)).collect();
        let hfont = CreateFontW(
            -(size.round() as i32).max(8),
            0,
            0,
            0,
            600,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            0,
            0,
            ANTIALIASED_QUALITY,
            0,
            face.as_ptr(),
        );
        let old_font = if !hfont.is_null() { SelectObject(dc, hfont) } else { std::ptr::null_mut() };
        SetBkMode(dc, 1); // TRANSPARENT
        let colorref = (color[0] as u32) | ((color[1] as u32) << 8) | ((color[2] as u32) << 16);
        SetTextColor(dc, colorref);
        let wtext: Vec<u16> = text.encode_utf16().collect();
        let mut rect = Rect32 { left: 0, top: 0, right: tw, bottom: th };
        DrawTextW(dc, wtext.as_ptr(), wtext.len() as i32, &mut rect, DT_LEFT | DT_TOP | DT_SINGLELINE | DT_NOPREFIX);
        let src = std::slice::from_raw_parts(bits as *const u8, (tw as usize) * (th as usize) * 4);
        for py in 0..th {
            let dy = y0 + py;
            if dy < 0 || dy >= h as i32 {
                continue;
            }
            for px in 0..tw {
                let dx = x0 + px;
                if dx < 0 || dx >= w as i32 {
                    continue;
                }
                let si = ((py as usize) * (tw as usize) + px as usize) * 4;
                // DIB 为 BGRA；抗锯齿红字用最大通道近似覆盖率
                let cov = src[si].max(src[si + 1]).max(src[si + 2]) as f32 / 255.0;
                if cov > 0.01 {
                    blend_px(buf, w, h, dx, dy, color, cov);
                }
            }
        }
        if !old_font.is_null() {
            SelectObject(dc, old_font);
        }
        if !hfont.is_null() {
            DeleteObject(hfont);
        }
        SelectObject(dc, old);
        DeleteObject(hbmp);
        DeleteDC(dc);
    }
}

fn apply_shapes(part: &mut Shot, shapes: &[Shape], ox: f32, oy: f32) {
    let w = part.w;
    let h = part.h;
    for sh in shapes {
        match sh {
            Shape::Rect { a, b } => {
                let x0 = a.x.min(b.x) - ox;
                let y0 = a.y.min(b.y) - oy;
                let x1 = a.x.max(b.x) - ox;
                let y1 = a.y.max(b.y) - oy;
                let t = 3.0;
                draw_line_px(&mut part.rgba, w, h, egui::pos2(x0, y0), egui::pos2(x1, y0), t, SHAPE_RED);
                draw_line_px(&mut part.rgba, w, h, egui::pos2(x1, y0), egui::pos2(x1, y1), t, SHAPE_RED);
                draw_line_px(&mut part.rgba, w, h, egui::pos2(x1, y1), egui::pos2(x0, y1), t, SHAPE_RED);
                draw_line_px(&mut part.rgba, w, h, egui::pos2(x0, y1), egui::pos2(x0, y0), t, SHAPE_RED);
            }
            Shape::Arrow { a, b } => {
                draw_arrow_px(&mut part.rgba, w, h, egui::pos2(a.x - ox, a.y - oy), egui::pos2(b.x - ox, b.y - oy), 3.0, SHAPE_RED);
            }
            Shape::Pen { pts } => {
                for pair in pts.windows(2) {
                    draw_line_px(
                        &mut part.rgba,
                        w,
                        h,
                        egui::pos2(pair[0].x - ox, pair[0].y - oy),
                        egui::pos2(pair[1].x - ox, pair[1].y - oy),
                        3.0,
                        SHAPE_RED,
                    );
                }
            }
            Shape::Mosaic { a, b } => {
                let x0 = ((a.x.min(b.x) - ox).floor() as i32).clamp(0, w as i32);
                let y0 = ((a.y.min(b.y) - oy).floor() as i32).clamp(0, h as i32);
                let x1 = ((a.x.max(b.x) - ox).ceil() as i32).clamp(0, w as i32);
                let y1 = ((a.y.max(b.y) - oy).ceil() as i32).clamp(0, h as i32);
                let block = 12i32;
                let mut by = y0;
                while by < y1 {
                    let mut bx = x0;
                    let ye = (by + block).min(y1);
                    while bx < x1 {
                        let xe = (bx + block).min(x1);
                        let mut sum = [0u64; 3];
                        let mut cnt = 0u64;
                        for yy in by..ye {
                            for xx in bx..xe {
                                let i = ((yy as u32 * w + xx as u32) * 4) as usize;
                                sum[0] += part.rgba[i] as u64;
                                sum[1] += part.rgba[i + 1] as u64;
                                sum[2] += part.rgba[i + 2] as u64;
                                cnt += 1;
                            }
                        }
                        if cnt > 0 {
                            let avg = [(sum[0] / cnt) as u8, (sum[1] / cnt) as u8, (sum[2] / cnt) as u8];
                            for yy in by..ye {
                                for xx in bx..xe {
                                    let i = ((yy as u32 * w + xx as u32) * 4) as usize;
                                    part.rgba[i] = avg[0];
                                    part.rgba[i + 1] = avg[1];
                                    part.rgba[i + 2] = avg[2];
                                    part.rgba[i + 3] = 255;
                                }
                            }
                        }
                        bx += block;
                    }
                    by += block;
                }
            }
            Shape::Text { pos, text, size } => {
                draw_text_px(&mut part.rgba, w, h, pos.x - ox, pos.y - oy, text, *size, SHAPE_RED);
            }
        }
    }
}

/// 命令行入口：`qwen4ctl shot --mode <full|region|window> --out <png> [--delay ms]`
/// 返回进程退出码：0 成功，2 用户取消，1 失败
pub fn run_cli(mode: &str, out: &Path, delay_ms: u64, restore: isize) -> i32 {
    let _ = std::fs::remove_file(out);
    std::thread::sleep(std::time::Duration::from_millis(delay_ms));
    // full=主屏整屏；all=整个虚拟桌面（多屏）。overlay 只在主屏全屏显示，避免跨屏窗口被系统限制尺寸
    let shot = match if mode == "all" { capture_virtual() } else { capture_primary() } {
        Some(s) => s,
        None => {
            eprintln!("抓屏失败");
            return 1;
        }
    };
    if mode == "full" || mode == "all" {
        copy_to_clipboard(&shot);
        let code = match save_png(out, &shot) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("{e}");
                1
            }
        };
        restore_window(restore);
        return code;
    }

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_fullscreen(true)
            .with_decorations(false)
            .with_always_on_top()
            .with_title("qwen4ctl 截图"),
        vsync: true,
        ..Default::default()
    };
    let window_mode = mode == "window";
    let out_path = out.to_path_buf();
    let res = eframe::run_native(
        "qwen4ctl 截图",
        options,
        Box::new(move |cc| {
            // 覆盖层是独立 eframe 实例，需自行加载中文字体，否则提示文字显示成方块
            let mut fonts = egui::FontDefinitions::default();
            fonts.font_data.clear();
            fonts.families.clear();
            if let Ok(bytes) = std::fs::read(r"C://Windows//Fonts//msyh.ttc")
                .or_else(|_| std::fs::read(r"C://Windows//Fonts//simhei.ttf"))
            {
                fonts.font_data.insert("cjk".to_owned(), egui::FontData::from_owned(bytes));
                fonts.families.insert(egui::FontFamily::Proportional, vec!["cjk".to_owned()]);
                fonts.families.insert(egui::FontFamily::Monospace, vec!["cjk".to_owned()]);
                cc.egui_ctx.set_fonts(fonts);
            }
            let img = egui::ColorImage::from_rgba_unmultiplied(
                [shot.w as usize, shot.h as usize],
                &shot.rgba,
            );
            let tex = cc.egui_ctx.load_texture("shot", img, egui::TextureOptions::LINEAR);
            let windows = if window_mode { list_windows(0, 0) } else { Vec::new() };
            Ok(Box::new(Overlay {
                shot,
                tex,
                windows,
                window_mode,
                out: out_path,
                first: true,
                sel: None,
                drag: None,
                tool: Tool::Select,
                shapes: Vec::new(),
                active_shape: None,
                text_edit: None,
                toolbar_rect: None,
                text_edit_rect: None,
                hover_win: None,
            }))
        }),
    );
    restore_window(restore);
    if res.is_err() {
        return 1;
    }
    // 覆盖层关闭后判断是否真的写出了文件（run_cli 开头已删除旧文件）
    if out.exists() {
        0
    } else {
        2
    }
}

#[cfg(test)]
mod content_tests {
    use super::extract_message_content;

    #[test]
    fn extracts_content_with_json_whitespace() {
        let spaced = r#"{"choices": [{"message": {"role": "assistant", "content" : "OK"}}]}"#;
        assert_eq!(extract_message_content(spaced).as_deref(), Some("OK"));
        let empty = r#"{"choices":[{"message":{"content" : ""}}]}"#;
        assert_eq!(extract_message_content(empty).as_deref(), Some(""));
        let escaped = r#"{"choices":[{"message":{"content":"a\"b"}}]}"#;
        assert_eq!(extract_message_content(escaped).as_deref(), Some("a\"b"));
    }
}
