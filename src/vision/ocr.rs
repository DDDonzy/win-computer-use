use crate::config::{
    CAPABILITIES_OCR_PROBE_TIMEOUT_MS, MAX_ORPHANED_WORKERS_PER_KIND, WORKER_OP_TIMEOUT_MS,
};
use crate::error::{AppError, AppResult};
use crate::types::{CancelToken, OcrInfo, OcrLine, OcrResult, OcrWord, Rect, TextMatch};
use crate::vision::image::StoredImage;
use crate::vision::ops::{crop_rgba_slice, resolve_region};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};
use windows::Globalization::Language;
use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::Streams::Buffer;
use windows::Win32::System::WinRT::{IBufferByteAccess, RO_INIT_MULTITHREADED, RoInitialize};
use windows::core::{HSTRING, Interface};

const WAIT_SLICE: Duration = Duration::from_millis(25);

struct OrphanSlotGuard {
    active_orphaned: Arc<AtomicUsize>,
    orphaned: Arc<AtomicBool>,
}

impl Drop for OrphanSlotGuard {
    fn drop(&mut self) {
        if self.orphaned.load(Ordering::Acquire) {
            self.active_orphaned.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

enum OcrCommand {
    AvailableLanguages {
        gen_id: u64,
        reply: mpsc::SyncSender<(u64, Vec<String>)>,
    },
    Recognize {
        gen_id: u64,
        rgba: Vec<u8>,
        width: u32,
        height: u32,
        offset_x: u32,
        offset_y: u32,
        lang: Option<String>,
        reply: mpsc::SyncSender<(u64, AppResult<OcrResult>)>,
    },
    #[cfg(test)]
    TestDelay {
        gen_id: u64,
        sleep_dur: Duration,
        reply: mpsc::SyncSender<(u64, AppResult<OcrResult>)>,
    },
}

struct OcrWorkerHandle {
    tx: mpsc::Sender<OcrCommand>,
    orphaned: Arc<AtomicBool>,
}

struct OcrWorkerPool {
    worker: Mutex<Option<OcrWorkerHandle>>,
    active_orphaned: Arc<AtomicUsize>,
    next_gen: AtomicU64,
}

impl OcrWorkerPool {
    fn new() -> Self {
        Self {
            worker: Mutex::new(None),
            active_orphaned: Arc::new(AtomicUsize::new(0)),
            next_gen: AtomicU64::new(1),
        }
    }

    fn send<F>(&self, build_cmd: F) -> AppResult<u64>
    where
        F: FnOnce(u64) -> OcrCommand,
    {
        if self.active_orphaned.load(Ordering::Acquire) >= MAX_ORPHANED_WORKERS_PER_KIND {
            return Err(AppError::guardrail(
                "worker_busy",
                "WinRT OCR worker is currently busy with an orphaned timed-out operation",
            ));
        }
        let mut guard = self
            .worker
            .lock()
            .map_err(|_| AppError::internal("OCR worker mutex poisoned"))?;
        if guard.is_none() {
            if self.active_orphaned.load(Ordering::Acquire) >= MAX_ORPHANED_WORKERS_PER_KIND {
                return Err(AppError::guardrail(
                    "worker_busy",
                    "WinRT OCR worker is currently busy with an orphaned timed-out operation",
                ));
            }
            *guard = Some(spawn_ocr_mta_worker(Arc::clone(&self.active_orphaned))?);
        }
        let gen_id = self.next_gen.fetch_add(1, Ordering::Relaxed);
        if guard.as_ref().unwrap().tx.send(build_cmd(gen_id)).is_err() {
            *guard = None;
            return Err(AppError::internal("WinRT OCR worker thread terminated"));
        }
        Ok(gen_id)
    }

    fn detach_active_worker(&self) {
        if let Ok(mut guard) = self.worker.lock()
            && let Some(handle) = guard.take()
        {
            if !handle.orphaned.swap(true, Ordering::AcqRel) {
                self.active_orphaned.fetch_add(1, Ordering::AcqRel);
            }
            drop(handle);
        }
    }

    #[cfg(test)]
    fn active_orphaned_count(&self) -> usize {
        self.active_orphaned.load(Ordering::Acquire)
    }
}

static OCR_POOL: OnceLock<OcrWorkerPool> = OnceLock::new();

fn ocr_pool() -> &'static OcrWorkerPool {
    OCR_POOL.get_or_init(OcrWorkerPool::new)
}

fn spawn_ocr_mta_worker(active_orphaned: Arc<AtomicUsize>) -> AppResult<OcrWorkerHandle> {
    let (tx, rx) = mpsc::channel::<OcrCommand>();
    let orphaned = Arc::new(AtomicBool::new(false));
    let orphaned_for_thread = Arc::clone(&orphaned);

    std::thread::Builder::new()
        .name("winrt-ocr-worker".to_string())
        .spawn(move || {
            let _orphan_guard = OrphanSlotGuard {
                active_orphaned,
                orphaned: orphaned_for_thread,
            };
            unsafe {
                let _ = RoInitialize(RO_INIT_MULTITHREADED);
            }
            while let Ok(cmd) = rx.recv() {
                match cmd {
                    OcrCommand::AvailableLanguages { gen_id, reply } => {
                        let langs = query_available_languages_on_mta();
                        let _ = reply.send((gen_id, langs));
                    }
                    OcrCommand::Recognize {
                        gen_id,
                        rgba,
                        width,
                        height,
                        offset_x,
                        offset_y,
                        lang,
                        reply,
                    } => {
                        let res = recognize_on_mta(
                            &rgba,
                            width,
                            height,
                            offset_x,
                            offset_y,
                            lang.as_deref(),
                        );
                        let _ = reply.send((gen_id, res));
                    }
                    #[cfg(test)]
                    OcrCommand::TestDelay {
                        gen_id,
                        sleep_dur,
                        reply,
                    } => {
                        std::thread::sleep(sleep_dur);
                        let _ = reply.send((
                            gen_id,
                            Ok(OcrResult {
                                text: "late".to_string(),
                                lang: "en-US".to_string(),
                                lines: Vec::new(),
                            }),
                        ));
                    }
                }
            }
        })
        .map_err(|e| AppError::internal(format!("Failed to spawn WinRT OCR worker: {e}")))?;

    Ok(OcrWorkerHandle { tx, orphaned })
}

fn query_available_languages_on_mta() -> Vec<String> {
    let Ok(langs) = OcrEngine::AvailableRecognizerLanguages() else {
        return Vec::new();
    };
    let count = langs.Size().unwrap_or(0);
    let mut out = Vec::with_capacity(count as usize);
    for i in 0..count {
        if let Ok(lang) = langs.GetAt(i)
            && let Ok(tag) = lang.LanguageTag()
        {
            out.push(tag.to_string_lossy());
        }
    }
    out
}

fn create_ocr_engine(lang: Option<&str>) -> AppResult<OcrEngine> {
    if let Some(tag) = lang.filter(|s| !s.trim().is_empty()) {
        let language = Language::CreateLanguage(&HSTRING::from(tag))
            .map_err(|e| AppError::invalid_arg(format!("Invalid OCR language tag '{tag}': {e}")))?;
        let supported = OcrEngine::IsLanguageSupported(&language)?;
        if !supported {
            return Err(AppError::invalid_arg(format!(
                "OCR language '{tag}' is not installed/supported on this system"
            )));
        }
        OcrEngine::TryCreateFromLanguage(&language)
            .map_err(|e| AppError::win32(format!("Failed to create OcrEngine for '{tag}': {e}")))
    } else {
        OcrEngine::TryCreateFromUserProfileLanguages().map_err(|e| {
            AppError::win32(format!(
                "Failed to create OcrEngine from user profile languages: {e}"
            ))
        })
    }
}

fn is_cjk_or_fullwidth(c: char) -> bool {
    matches!(
        c as u32,
        0x3000..=0x303F
            | 0x3040..=0x309F
            | 0x30A0..=0x30FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xAC00..=0xD7AF
            | 0xF900..=0xFAFF
            | 0xFF01..=0xFF60
    )
}

/// Removes extraneous spaces that Windows WinRT OCR inserts between adjacent CJK/fullwidth
/// characters while preserving spaces between Latin/ASCII words and line breaks.
pub fn clean_ocr_cjk_spaces(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    let mut last_non_space: Option<char> = None;

    while i < chars.len() {
        let c = chars[i];
        if c == ' ' || c == '\t' {
            let mut j = i + 1;
            while j < chars.len() && (chars[j] == ' ' || chars[j] == '\t') {
                j += 1;
            }
            let next_non_space = chars.get(j).copied().filter(|&nc| nc != '\n' && nc != '\r');
            let between_cjk = last_non_space.is_some_and(is_cjk_or_fullwidth)
                && next_non_space.is_some_and(is_cjk_or_fullwidth);
            if !between_cjk && last_non_space.is_some() && next_non_space.is_some() {
                out.push(' ');
            }
            i = j;
        } else {
            out.push(c);
            if c == '\n' || c == '\r' {
                last_non_space = None;
            } else {
                last_non_space = Some(c);
            }
            i += 1;
        }
    }
    out
}

fn normalize_phrase_for_match(raw: &str) -> String {
    let cleaned = clean_ocr_cjk_spaces(raw.trim());
    let mut out = String::with_capacity(cleaned.len());
    let mut prev_space = false;
    for c in cleaned.chars() {
        if c.is_whitespace() {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
        } else {
            for lc in c.to_lowercase() {
                out.push(lc);
            }
            prev_space = false;
        }
    }
    out.trim_end().to_string()
}

fn join_ocr_words_clean(words: &[OcrWord]) -> String {
    let joined = words
        .iter()
        .map(|w| w.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    clean_ocr_cjk_spaces(&joined)
}

fn union_word_bbox(words: &[OcrWord]) -> [u32; 4] {
    let mut min_x = u32::MAX;
    let mut min_y = u32::MAX;
    let mut max_x = 0u32;
    let mut max_y = 0u32;
    for w in words {
        let [x, y, ww, wh] = w.bbox;
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x.saturating_add(ww));
        max_y = max_y.max(y.saturating_add(wh));
    }
    if min_x == u32::MAX {
        [0, 0, 0, 0]
    } else {
        [
            min_x,
            min_y,
            max_x.saturating_sub(min_x),
            max_y.saturating_sub(min_y),
        ]
    }
}

/// Finds all minimal contiguous word spans in `ocr` matching `query` (case-insensitive,
/// handling multi-word English phrases and space-free CJK spans) and shifts bounding boxes
/// by `(window_offset_x, window_offset_y)` into 1:1 window-local physical coordinates.
pub fn match_ocr_phrases(
    ocr: &OcrResult,
    query: &str,
    exact: bool,
    window_offset_x: i32,
    window_offset_y: i32,
) -> AppResult<Vec<TextMatch>> {
    let q_norm = normalize_phrase_for_match(query);
    if q_norm.is_empty() {
        return Err(AppError::invalid_arg("find_text query cannot be empty"));
    }
    let matches_norm = |span_norm: &str| -> bool {
        if exact {
            span_norm == q_norm
        } else {
            span_norm.contains(&q_norm)
        }
    };

    let mut out = Vec::new();
    for line in &ocr.lines {
        if line.words.is_empty() {
            let line_norm = normalize_phrase_for_match(&line.text);
            if matches_norm(&line_norm) {
                let [lx, ly, lw, lh] = line.bbox;
                let wx = window_offset_x.saturating_add(lx as i32);
                let wy = window_offset_y.saturating_add(ly as i32);
                let ww = lw as i32;
                let wh = lh as i32;
                out.push(TextMatch {
                    text: line.text.clone(),
                    bbox: [wx, wy, ww, wh],
                    center: [wx + ww / 2, wy + wh / 2],
                });
            }
            continue;
        }

        let words = &line.words;
        let mut cursor = 0usize;
        while cursor < words.len() {
            let mut found_span: Option<(usize, usize, String)> = None;
            'outer: for start in cursor..words.len() {
                for j in start..words.len() {
                    let raw_span = join_ocr_words_clean(&words[start..=j]);
                    let span_norm = normalize_phrase_for_match(&raw_span);
                    if matches_norm(&span_norm) {
                        let mut left = start;
                        while left < j {
                            let tighter = join_ocr_words_clean(&words[(left + 1)..=j]);
                            if matches_norm(&normalize_phrase_for_match(&tighter)) {
                                left += 1;
                            } else {
                                break;
                            }
                        }
                        let tight_text = join_ocr_words_clean(&words[left..=j]);
                        found_span = Some((left, j, tight_text));
                        break 'outer;
                    }
                    if exact && span_norm.len() > q_norm.len() {
                        break;
                    }
                }
            }
            if let Some((left, right, text)) = found_span {
                let [bx, by, bw, bh] = union_word_bbox(&words[left..=right]);
                let wx = window_offset_x.saturating_add(bx as i32);
                let wy = window_offset_y.saturating_add(by as i32);
                let ww = bw as i32;
                let wh = bh as i32;
                out.push(TextMatch {
                    text,
                    bbox: [wx, wy, ww, wh],
                    center: [wx + ww / 2, wy + wh / 2],
                });
                cursor = right + 1;
            } else {
                break;
            }
        }
    }
    Ok(out)
}

fn recognize_on_mta(
    rgba: &[u8],
    width: u32,
    height: u32,
    offset_x: u32,
    offset_y: u32,
    lang: Option<&str>,
) -> AppResult<OcrResult> {
    let max_dim = OcrEngine::MaxImageDimension().unwrap_or(4096);
    if width > max_dim || height > max_dim {
        return Err(AppError::invalid_arg(format!(
            "OCR image {}x{} exceeds WinRT OcrEngine::MaxImageDimension ({max_dim})",
            width, height
        )));
    }

    let engine = create_ocr_engine(lang)?;
    let used_lang = engine
        .RecognizerLanguage()
        .and_then(|l| l.LanguageTag())
        .map(|s| s.to_string_lossy())
        .unwrap_or_else(|_| lang.unwrap_or("unknown").to_string());

    let byte_len = u32::try_from(rgba.len())
        .map_err(|_| AppError::invalid_arg("OCR image buffer exceeds u32 byte limit"))?;
    let buffer = Buffer::Create(byte_len)?;
    buffer.SetLength(byte_len)?;
    let byte_access: IBufferByteAccess = buffer.cast()?;
    unsafe {
        let dst = byte_access.Buffer()?;
        std::ptr::copy_nonoverlapping(rgba.as_ptr(), dst, rgba.len());
    }

    let bitmap = SoftwareBitmap::CreateCopyFromBuffer(
        &buffer,
        BitmapPixelFormat::Rgba8,
        width as i32,
        height as i32,
    )?;

    let async_op = engine.RecognizeAsync(&bitmap)?;
    let winrt_result = async_op.join()?;
    let full_text = clean_ocr_cjk_spaces(&winrt_result.Text()?.to_string_lossy());

    let winrt_lines = winrt_result.Lines()?;
    let line_count = winrt_lines.Size()?;
    let mut lines = Vec::with_capacity(line_count as usize);

    for li in 0..line_count {
        let line = winrt_lines.GetAt(li)?;
        let line_text = clean_ocr_cjk_spaces(&line.Text()?.to_string_lossy());
        let winrt_words = line.Words()?;
        let word_count = winrt_words.Size()?;
        let mut words = Vec::with_capacity(word_count as usize);

        let mut min_x = u32::MAX;
        let mut min_y = u32::MAX;
        let mut max_x = 0u32;
        let mut max_y = 0u32;

        for wi in 0..word_count {
            let word = winrt_words.GetAt(wi)?;
            let word_text = word.Text()?.to_string_lossy();
            let rect = word.BoundingRect()?;

            let wx = offset_x.saturating_add(rect.X.max(0.0).floor() as u32);
            let wy = offset_y.saturating_add(rect.Y.max(0.0).floor() as u32);
            let ww = rect.Width.max(0.0).ceil() as u32;
            let wh = rect.Height.max(0.0).ceil() as u32;

            min_x = min_x.min(wx);
            min_y = min_y.min(wy);
            max_x = max_x.max(wx.saturating_add(ww));
            max_y = max_y.max(wy.saturating_add(wh));

            words.push(OcrWord {
                text: word_text,
                bbox: [wx, wy, ww, wh],
            });
        }

        let line_bbox = if words.is_empty() {
            [offset_x, offset_y, 0, 0]
        } else {
            [
                min_x,
                min_y,
                max_x.saturating_sub(min_x),
                max_y.saturating_sub(min_y),
            ]
        };

        lines.push(OcrLine {
            text: line_text,
            bbox: line_bbox,
            words,
        });
    }

    Ok(OcrResult {
        text: full_text,
        lang: used_lang,
        lines,
    })
}

fn available_ocr_languages_in_pool(pool: &OcrWorkerPool, timeout: Duration) -> Vec<String> {
    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
    let Ok(gen_id) = pool.send(|gen_id| OcrCommand::AvailableLanguages {
        gen_id,
        reply: reply_tx,
    }) else {
        return Vec::new();
    };
    let deadline = Instant::now() + timeout;
    loop {
        let now = Instant::now();
        if now >= deadline {
            pool.detach_active_worker();
            return Vec::new();
        }
        let slice = deadline.saturating_duration_since(now).min(WAIT_SLICE);
        match reply_rx.recv_timeout(slice) {
            Ok((rx_gen, langs)) => {
                if rx_gen == gen_id {
                    return langs;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => return Vec::new(),
        }
    }
}

/// Lists installed WinRT OCR recognizer language tags (e.g. `["en-US", "zh-Hans-CN"]`)
/// with a short non-blocking timeout (`CAPABILITIES_OCR_PROBE_TIMEOUT_MS`).
pub fn available_ocr_languages() -> Vec<String> {
    available_ocr_languages_in_pool(
        ocr_pool(),
        Duration::from_millis(CAPABILITIES_OCR_PROBE_TIMEOUT_MS),
    )
}

/// Returns `OcrInfo` for `computer_capabilities` (non-blocking 300ms probe cap).
pub fn ocr_info() -> OcrInfo {
    let languages = available_ocr_languages();
    OcrInfo {
        available: !languages.is_empty(),
        languages,
    }
}

/// Runs Windows native WinRT OCR (`Windows.Media.Ocr.OcrEngine`) on `img` (or `region`),
/// returning all line/word bounding boxes shifted into `img` pixel space.
pub fn img_ocr(
    img: &StoredImage,
    region: Option<Rect>,
    lang: Option<&str>,
) -> AppResult<OcrResult> {
    img_ocr_with_cancel(
        img,
        region,
        lang,
        Instant::now() + Duration::from_millis(WORKER_OP_TIMEOUT_MS),
        &CancelToken::new(),
        None,
    )
}

pub fn img_ocr_with_cancel(
    img: &StoredImage,
    region: Option<Rect>,
    lang: Option<&str>,
    deadline: Instant,
    cancel: &CancelToken,
    emergency_stop_fn: Option<&dyn Fn() -> bool>,
) -> AppResult<OcrResult> {
    if cancel.is_esc_cancelled() || emergency_stop_fn.is_some_and(|f| f()) {
        return Err(AppError::emergency_stop());
    }
    if cancel.is_client_cancelled() {
        return Err(AppError::new("cancelled", "WinRT OCR cancelled by client"));
    }
    if Instant::now() >= deadline {
        return Err(AppError::timeout("WinRT OCR timed out"));
    }
    let (rx, ry, rw, rh) = resolve_region(img.width, img.height, region)?;
    let rgba_roi = if rx == 0 && ry == 0 && rw == img.width && rh == img.height {
        let expected = (img.width as usize) * (img.height as usize) * 4;
        if img.rgba.len() < expected {
            return Err(AppError::internal("Image RGBA buffer truncated"));
        }
        img.rgba[..expected].to_vec()
    } else {
        crop_rgba_slice(&img.rgba, img.width, img.height, rx, ry, rw, rh)?
    };

    let pool = ocr_pool();
    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
    let gen_id = pool.send(|gen_id| OcrCommand::Recognize {
        gen_id,
        rgba: rgba_roi,
        width: rw,
        height: rh,
        offset_x: rx,
        offset_y: ry,
        lang: lang.map(|s| s.to_string()),
        reply: reply_tx,
    })?;

    wait_ocr_reply(pool, gen_id, &reply_rx, deadline, cancel, emergency_stop_fn)
}

fn wait_ocr_reply(
    pool: &OcrWorkerPool,
    expected_gen: u64,
    reply_rx: &mpsc::Receiver<(u64, AppResult<OcrResult>)>,
    deadline: Instant,
    cancel: &CancelToken,
    emergency_stop_fn: Option<&dyn Fn() -> bool>,
) -> AppResult<OcrResult> {
    let effective_deadline =
        deadline.min(Instant::now() + Duration::from_millis(WORKER_OP_TIMEOUT_MS));
    loop {
        if cancel.is_esc_cancelled() || emergency_stop_fn.is_some_and(|f| f()) {
            pool.detach_active_worker();
            return Err(AppError::emergency_stop());
        }
        if cancel.is_client_cancelled() {
            pool.detach_active_worker();
            return Err(AppError::new("cancelled", "WinRT OCR cancelled by client"));
        }
        let now = Instant::now();
        if now >= effective_deadline {
            pool.detach_active_worker();
            return Err(AppError::timeout("WinRT OCR timed out"));
        }
        let slice = effective_deadline
            .saturating_duration_since(now)
            .min(WAIT_SLICE);
        match reply_rx.recv_timeout(slice) {
            Ok((gen_id, res)) => {
                if gen_id == expected_gen {
                    return res;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(AppError::internal("WinRT OCR worker failed to reply"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::c_void;
    use std::mem::size_of;
    use windows::Win32::Foundation::COLORREF;
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CLIP_DEFAULT_PRECIS, CreateCompatibleDC,
        CreateDIBSection, CreateFontW, DEFAULT_CHARSET, DEFAULT_PITCH, DEFAULT_QUALITY,
        DIB_RGB_COLORS, DeleteDC, DeleteObject, FF_SWISS, FW_BOLD, HGDIOBJ, OUT_DEFAULT_PRECIS,
        SelectObject, SetBkColor, SetTextColor, TextOutW,
    };
    use windows::core::w;

    fn bgra_dib_to_rgba_for_test(bgra: &[u8]) -> Vec<u8> {
        let mut rgba = Vec::with_capacity(bgra.len());
        for px in bgra.as_chunks::<4>().0 {
            rgba.push(px[2]);
            rgba.push(px[1]);
            rgba.push(px[0]);
            rgba.push(255);
        }
        rgba
    }

    fn render_synthetic_text_image(
        w: u32,
        h: u32,
        text_x: i32,
        text_y: i32,
        text: &str,
    ) -> StoredImage {
        unsafe {
            let dc = CreateCompatibleDC(None);
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w as i32,
                    biHeight: -(h as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                bmiColors: [Default::default()],
            };
            let mut bits: *mut c_void = std::ptr::null_mut();
            let hbmp =
                CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
            let old_bmp = SelectObject(dc, HGDIOBJ(hbmp.0));

            let byte_len = (w as usize) * (h as usize) * 4;
            // Fill white background
            std::ptr::write_bytes(bits as *mut u8, 0xFF, byte_len);

            let font = CreateFontW(
                40,
                0,
                0,
                0,
                FW_BOLD.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                DEFAULT_QUALITY,
                (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
                w!("Arial"),
            );
            let old_font = SelectObject(dc, HGDIOBJ(font.0));
            SetBkColor(dc, COLORREF(0x00FF_FFFF));
            SetTextColor(dc, COLORREF(0x0000_0000));
            let wide: Vec<u16> = text.encode_utf16().collect();
            let _ = TextOutW(dc, text_x, text_y, &wide);

            let mut bgra = vec![0u8; byte_len];
            std::ptr::copy_nonoverlapping(bits as *const u8, bgra.as_mut_ptr(), byte_len);

            let _ = SelectObject(dc, old_font);
            let _ = DeleteObject(HGDIOBJ(font.0));
            let _ = SelectObject(dc, old_bmp);
            let _ = DeleteObject(HGDIOBJ(hbmp.0));
            let _ = DeleteDC(dc);

            StoredImage {
                id: "ocr_test".into(),
                width: w,
                height: h,
                rgba: bgra_dib_to_rgba_for_test(&bgra),
                hwnd: 0,
                origin_screen_x: 0,
                origin_screen_y: 0,
                window_offset_x: 0,
                window_offset_y: 0,
                dpi: 96,
                client_only: false,
                source: Default::default(),
                pid: 0,
                win_w: w,
                win_h: h,
                client_offset: [0, 0],
                scope: Default::default(),
            }
        }
    }

    #[test]
    fn ocr_languages_and_info_available() {
        let langs = available_ocr_languages();
        assert!(
            !langs.is_empty(),
            "Expected at least one WinRT OCR language installed"
        );
        let info = ocr_info();
        assert!(info.available);
        assert_eq!(info.languages, langs);
    }

    #[test]
    fn ocr_recognizes_synthetic_text_and_shifts_region_bbox() {
        let langs = available_ocr_languages();
        let target_lang = langs
            .iter()
            .find(|l| l.eq_ignore_ascii_case("en-US"))
            .map(String::as_str)
            .or_else(|| langs.first().map(String::as_str));

        // Blank image returns empty text cleanly
        let blank = StoredImage {
            id: "blank".into(),
            width: 100,
            height: 60,
            rgba: vec![255; 100 * 60 * 4],
            hwnd: 0,
            origin_screen_x: 0,
            origin_screen_y: 0,
            window_offset_x: 0,
            window_offset_y: 0,
            dpi: 96,
            client_only: false,
            source: Default::default(),
            pid: 0,
            win_w: 100,
            win_h: 60,
            client_offset: [0, 0],
            scope: Default::default(),
        };
        let blank_res = img_ocr(&blank, None, target_lang).unwrap();
        assert!(blank_res.text.trim().is_empty());

        // Rendered text at (120, 60) inside 500x200 image, cropped with region [100, 40, 360, 100]
        let img = render_synthetic_text_image(500, 200, 120, 60, "HELLO RUST 2026");
        let res = img_ocr(&img, Some(Rect::new(100, 40, 360, 100)), target_lang).unwrap();
        let upper = res.text.to_uppercase();
        assert!(
            upper.contains("HELLO") || upper.contains("RUST"),
            "Expected WinRT OCR to recognize rendered text, got: {:?}",
            res.text
        );
        assert!(!res.lines.is_empty());
        // Verify bbox was shifted by region origin (100, 40) into full image coordinates
        let line_bbox = res.lines[0].bbox;
        assert!(
            line_bbox[0] >= 100 && line_bbox[1] >= 40,
            "Expected shifted bbox >= (100, 40), got {:?}",
            line_bbox
        );
    }

    #[test]
    fn ocr_bounded_worker_caps_orphans_discards_late_reply_and_degrades_info() {
        let pool = OcrWorkerPool::new();
        let (tx, rx) = mpsc::sync_channel(1);
        let gen_id = pool
            .send(|gen_id| OcrCommand::TestDelay {
                gen_id,
                sleep_dur: Duration::from_millis(200),
                reply: tx,
            })
            .unwrap();

        let err = wait_ocr_reply(
            &pool,
            gen_id,
            &rx,
            Instant::now() + Duration::from_millis(40),
            &CancelToken::new(),
            None,
        )
        .unwrap_err();
        assert_eq!(err.code, "timeout");
        assert_eq!(pool.active_orphaned_count(), 1);

        // While orphan is active, capabilities probe degrades cleanly and new OCR fails fast.
        assert!(available_ocr_languages_in_pool(&pool, Duration::from_millis(50)).is_empty());
        let (tx2, _rx2) = mpsc::sync_channel(1);
        let busy_err = pool
            .send(|g| OcrCommand::TestDelay {
                gen_id: g,
                sleep_dur: Duration::from_millis(10),
                reply: tx2,
            })
            .unwrap_err();
        assert_eq!(busy_err.code, "worker_busy");

        // Wait for orphan to finish; late reply arrives on rx, verify generation check discards stale gen.
        let start = Instant::now();
        while pool.active_orphaned_count() > 0 {
            assert!(start.elapsed() < Duration::from_secs(2));
            std::thread::sleep(Duration::from_millis(15));
        }

        // Verify stale generation ID is discarded if delivered into a channel.
        let (stale_tx, stale_rx) = mpsc::sync_channel(2);
        let _ = stale_tx.send((
            999_999,
            Ok(OcrResult {
                text: "stale".into(),
                lang: "en-US".into(),
                lines: Vec::new(),
            }),
        ));
        let _ = stale_tx.send((
            42,
            Ok(OcrResult {
                text: "fresh".into(),
                lang: "en-US".into(),
                lines: Vec::new(),
            }),
        ));
        let res = wait_ocr_reply(
            &pool,
            42,
            &stale_rx,
            Instant::now() + Duration::from_millis(200),
            &CancelToken::new(),
            None,
        )
        .unwrap();
        assert_eq!(res.text, "fresh");
    }

    #[test]
    fn clean_ocr_cjk_spaces_merges_cjk_gaps_and_preserves_ascii_words() {
        assert_eq!(clean_ocr_cjk_spaces("保 存 场 景"), "保存场景");
        assert_eq!(
            clean_ocr_cjk_spaces("文 件  另 存 为 （ .ma ）"),
            "文件另存为（ .ma ）"
        );
        assert_eq!(
            clean_ocr_cjk_spaces("打 开 File Name 窗 口"),
            "打开 File Name 窗口"
        );
        assert_eq!(clean_ocr_cjk_spaces("HELLO   RUST 2026"), "HELLO RUST 2026");
        assert_eq!(clean_ocr_cjk_spaces("第 一 行\n第 二 行"), "第一行\n第二行");
    }

    #[test]
    fn match_ocr_phrases_handles_multiword_cjk_case_and_window_offsets() {
        let ocr = OcrResult {
            text: String::new(),
            lang: "en-US".into(),
            lines: vec![
                OcrLine {
                    text: "File Edit Create Lights Directional Light Point Light".into(),
                    bbox: [0, 10, 600, 20],
                    words: vec![
                        OcrWord {
                            text: "File".into(),
                            bbox: [10, 10, 30, 20],
                        },
                        OcrWord {
                            text: "Edit".into(),
                            bbox: [50, 10, 30, 20],
                        },
                        OcrWord {
                            text: "Create".into(),
                            bbox: [90, 10, 50, 20],
                        },
                        OcrWord {
                            text: "Directional".into(),
                            bbox: [200, 10, 80, 20],
                        },
                        OcrWord {
                            text: "Light".into(),
                            bbox: [286, 10, 44, 20],
                        },
                        OcrWord {
                            text: "Point".into(),
                            bbox: [350, 10, 40, 20],
                        },
                        OcrWord {
                            text: "Light".into(),
                            bbox: [396, 10, 44, 20],
                        },
                    ],
                },
                OcrLine {
                    text: "保存场景 取消".into(),
                    bbox: [10, 50, 200, 24],
                    words: vec![
                        OcrWord {
                            text: "保".into(),
                            bbox: [10, 50, 20, 24],
                        },
                        OcrWord {
                            text: "存".into(),
                            bbox: [30, 50, 20, 24],
                        },
                        OcrWord {
                            text: "场".into(),
                            bbox: [50, 50, 20, 24],
                        },
                        OcrWord {
                            text: "景".into(),
                            bbox: [70, 50, 20, 24],
                        },
                        OcrWord {
                            text: "取".into(),
                            bbox: [120, 50, 20, 24],
                        },
                        OcrWord {
                            text: "消".into(),
                            bbox: [140, 50, 20, 24],
                        },
                    ],
                },
            ],
        };

        // Multi-word English case-insensitive + window offset shift (100, 200)
        let dir = match_ocr_phrases(&ocr, "directional light", false, 100, 200).unwrap();
        assert_eq!(dir.len(), 1);
        assert_eq!(dir[0].text, "Directional Light");
        assert_eq!(dir[0].bbox, [300, 210, 130, 20]);
        assert_eq!(dir[0].center, [365, 220]);

        // Duplicate word matches return multiple non-overlapping spans in reading order
        let lights = match_ocr_phrases(&ocr, "Light", true, 0, 0).unwrap();
        assert_eq!(lights.len(), 2);
        assert_eq!(lights[0].bbox, [286, 10, 44, 20]);
        assert_eq!(lights[1].bbox, [396, 10, 44, 20]);

        // CJK contiguous single-char words match space-free query
        let cjk = match_ocr_phrases(&ocr, "保存场景", true, 5, 10).unwrap();
        assert_eq!(cjk.len(), 1);
        assert_eq!(cjk[0].text, "保存场景");
        assert_eq!(cjk[0].bbox, [15, 60, 80, 24]);
        assert_eq!(cjk[0].center, [55, 72]);

        // Exact mode rejects partial substring
        let no_exact = match_ocr_phrases(&ocr, "Direct", true, 0, 0).unwrap();
        assert!(no_exact.is_empty());
    }
}
