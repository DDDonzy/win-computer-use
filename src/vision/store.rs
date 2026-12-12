pub use crate::config::{
    MAX_IMAGE_HANDLES, MAX_IMAGE_MEMORY_BYTES, MAX_INLINE_IMAGES, MAX_PREVIEW_VIEWS,
};
use crate::error::{AppError, AppResult};
use crate::types::{PreviewInfo, Rect, StoredImageSummary, format_hwnd};
pub use crate::vision::image::{CaptureSource, NewImageParams, PreviewView, StoredImage};
use crate::vision::ops::{bilinear_resize_rgba, crop_rgba_slice, resolve_region};
use base64::Engine as _;
use std::collections::{HashMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{BufWriter, Write};
use std::os::windows::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Threading::{
    GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};

const FILE_ATTRIBUTE_REPARSE_POINT_FLAG: u32 = 0x0400;
const STILL_ACTIVE_CODE: u32 = 259;

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);
static SESSION_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

fn is_path_reparse_point(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            meta.file_type().is_symlink()
                || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT_FLAG) != 0
        }
        Err(_) => false,
    }
}

fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

fn canonicalize_allowing_nonexistent_tail(abs_path: &Path) -> AppResult<PathBuf> {
    let mut existing = abs_path.to_path_buf();
    let mut tail = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name() else {
            return Err(AppError::guardrail(
                "invalid_path",
                format!("Path '{}' has no existing ancestor", abs_path.display()),
            ));
        };
        tail.push(name.to_os_string());
        if !existing.pop() {
            break;
        }
    }
    let mut canon = fs::canonicalize(&existing).map_err(|e| {
        AppError::io(format!(
            "Failed to canonicalize '{}': {e}",
            existing.display()
        ))
    })?;
    for seg in tail.into_iter().rev() {
        canon.push(seg);
    }
    Ok(canon)
}

fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    unsafe {
        match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(handle) => {
                let mut exit_code: u32 = 0;
                let ok = GetExitCodeProcess(handle, &mut exit_code).is_ok();
                let _ = CloseHandle(handle);
                ok && exit_code == STILL_ACTIVE_CODE
            }
            Err(err) => {
                // ERROR_ACCESS_DENIED (5) means process exists at higher privilege; keep its dir.
                err.code().0 as u32 == 0x8007_0005
            }
        }
    }
}

pub fn sessions_base_dir() -> PathBuf {
    std::env::temp_dir()
        .join("win-computer-use")
        .join("sessions")
}

/// Sweeps `%TEMP%\win-computer-use\sessions\` for stale directories owned by dead PIDs,
/// skipping any reparse points/symlinks.
pub fn sweep_stale_session_dirs() {
    let base = sessions_base_dir();
    if !base.exists() || is_path_reparse_point(&base) {
        return;
    }
    let Ok(entries) = fs::read_dir(&base) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if is_path_reparse_point(&p) {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_dir() || ft.is_symlink() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if let Some((pid_str, _)) = name_str.split_once('-')
            && let Ok(pid) = pid_str.parse::<u32>()
            && pid != std::process::id()
            && !is_pid_alive(pid)
        {
            let _ = fs::remove_dir_all(&p);
        }
    }
}

#[derive(Debug)]
pub struct SessionTempDir {
    root: PathBuf,
    previews_dir: PathBuf,
    saved_dir: PathBuf,
}

impl SessionTempDir {
    pub fn new() -> AppResult<Self> {
        sweep_stale_session_dirs();
        let base = sessions_base_dir();
        fs::create_dir_all(&base)?;

        let pid = std::process::id();
        let epoch_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();

        for _ in 0..32 {
            let seq = SESSION_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let root = base.join(format!("{pid}-{epoch_ms}-{seq}"));
            match fs::create_dir(&root) {
                Ok(()) => {
                    let previews_dir = root.join("previews");
                    let saved_dir = root.join("saved");
                    fs::create_dir_all(&previews_dir)?;
                    fs::create_dir_all(&saved_dir)?;
                    return Ok(Self {
                        root,
                        previews_dir,
                        saved_dir,
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        }
        Err(AppError::internal(
            "Failed to allocate unique SessionTempDir",
        ))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn previews_dir(&self) -> &Path {
        &self.previews_dir
    }

    pub fn saved_dir(&self) -> &Path {
        &self.saved_dir
    }

    pub fn next_preview_path(&self) -> PathBuf {
        let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        self.previews_dir.join(format!("preview_{seq}.png"))
    }

    pub fn next_saved_path(&self) -> PathBuf {
        let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        self.saved_dir.join(format!("saved_{seq}.png"))
    }
}

impl Drop for SessionTempDir {
    fn drop(&mut self) {
        if !is_path_reparse_point(&self.root) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}

fn path_starts_with_ci(path: &Path, root: &Path) -> bool {
    let mut path_it = path.components();
    for root_comp in root.components() {
        let Some(path_comp) = path_it.next() else {
            return false;
        };
        if cfg!(windows) {
            let p_str = path_comp.as_os_str().to_string_lossy().to_lowercase();
            let r_str = root_comp.as_os_str().to_string_lossy().to_lowercase();
            if p_str != r_str {
                return false;
            }
        } else if path_comp != root_comp {
            return false;
        }
    }
    true
}

/// Validates an explicit image export path against traversal (`..`),
/// Windows reparse-point / symlink ancestors, optional allowed root boundaries, and overwrite rules.
pub fn validate_png_export_path(
    path: &Path,
    allowed_roots: &[PathBuf],
    overwrite: bool,
) -> AppResult<PathBuf> {
    if path.as_os_str().to_string_lossy().trim().is_empty() {
        return Err(AppError::guardrail(
            "invalid_path",
            "Image export path cannot be empty",
        ));
    }

    for comp in path.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(AppError::guardrail(
                "path_traversal",
                format!(
                    "Path traversal ('..') is blocked in export path '{}'",
                    path.display()
                ),
            ));
        }
    }

    let abs_path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };

    // Walk component-by-component to catch junctions/symlinks on target or any existing ancestor.
    let mut prefix_walk = PathBuf::new();
    for comp in abs_path.components() {
        prefix_walk.push(comp.as_os_str());
        if matches!(comp, Component::Normal(_)) && is_path_reparse_point(&prefix_walk) {
            return Err(AppError::guardrail(
                "reparse_point_blocked",
                format!(
                    "Reparse point / symlink blocked at '{}'",
                    prefix_walk.display()
                ),
            ));
        }
    }

    let canon_target = canonicalize_allowing_nonexistent_tail(&abs_path)?;
    if !allowed_roots.is_empty() {
        let mut inside = false;
        for root in allowed_roots {
            let abs_root = if root.is_absolute() {
                root.clone()
            } else {
                std::env::current_dir()?.join(root)
            };
            if let Ok(canon_root) = canonicalize_allowing_nonexistent_tail(&abs_root)
                && path_starts_with_ci(&canon_target, &canon_root)
            {
                inside = true;
                break;
            }
        }
        if !inside {
            return Err(AppError::guardrail(
                "path_outside_allowed_roots",
                format!(
                    "Export path '{}' is outside allowed session/export roots",
                    path.display()
                ),
            ));
        }
    }

    if let Ok(meta) = fs::symlink_metadata(&canon_target) {
        if meta.file_type().is_symlink()
            || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT_FLAG) != 0
        {
            return Err(AppError::guardrail(
                "reparse_point_blocked",
                format!(
                    "Reparse point / symlink blocked at target '{}'",
                    path.display()
                ),
            ));
        }
        if meta.is_dir() {
            return Err(AppError::guardrail(
                "invalid_path",
                format!("Export path '{}' refers to a directory", path.display()),
            ));
        }
        if !overwrite {
            return Err(AppError::guardrail(
                "file_exists",
                format!(
                    "Export file '{}' already exists and overwrite=false",
                    path.display()
                ),
            ));
        }
    }

    Ok(strip_verbatim_prefix(&canon_target))
}

#[derive(Debug)]
pub struct ImageRegistry {
    next_id: u64,
    order: VecDeque<String>,
    images: HashMap<String, StoredImage>,
    total_bytes: usize,
    max_bytes: usize,
    max_handles: usize,
}

impl Default for ImageRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ImageRegistry {
    pub fn new() -> Self {
        Self::with_limits(MAX_IMAGE_MEMORY_BYTES, MAX_IMAGE_HANDLES)
    }

    pub fn with_limits(max_bytes: usize, max_handles: usize) -> Self {
        Self {
            next_id: 1,
            order: VecDeque::new(),
            images: HashMap::new(),
            total_bytes: 0,
            max_bytes,
            max_handles: max_handles.max(1),
        }
    }

    pub fn len(&self) -> usize {
        self.images.len()
    }

    pub fn is_empty(&self) -> bool {
        self.images.is_empty()
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    pub fn clear(&mut self) {
        self.order.clear();
        self.images.clear();
        self.total_bytes = 0;
    }

    pub fn get(&self, img_id: &str) -> AppResult<&StoredImage> {
        self.images.get(img_id).ok_or_else(|| {
            AppError::not_found(format!("Image handle '{img_id}' not found or evicted"))
        })
    }

    pub fn remove(&mut self, img_id: &str) -> Option<StoredImage> {
        if let Some(removed) = self.images.remove(img_id) {
            self.total_bytes = self.total_bytes.saturating_sub(removed.rgba.len());
            self.order.retain(|id| id != img_id);
            Some(removed)
        } else {
            None
        }
    }

    pub fn insert(&mut self, params: NewImageParams) -> AppResult<StoredImageSummary> {
        if params.width == 0 || params.height == 0 {
            return Err(AppError::invalid_arg("Cannot store zero-sized image"));
        }
        let expected = (params.width as usize)
            .checked_mul(params.height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| AppError::invalid_arg("Image dimensions overflow"))?;
        if params.rgba.len() != expected {
            return Err(AppError::invalid_arg(format!(
                "RGBA byte length {} does not match {}x{}x4 ({expected})",
                params.rgba.len(),
                params.width,
                params.height
            )));
        }
        if expected > self.max_bytes {
            return Err(AppError::invalid_arg(format!(
                "Image size ({expected} bytes) exceeds ImageRegistry cap ({} bytes)",
                self.max_bytes
            )));
        }

        while self.images.len() >= self.max_handles
            || self.total_bytes.saturating_add(expected) > self.max_bytes
        {
            if let Some(oldest_id) = self.order.pop_front() {
                if let Some(evicted) = self.images.remove(&oldest_id) {
                    self.total_bytes = self.total_bytes.saturating_sub(evicted.rgba.len());
                }
            } else {
                break;
            }
        }

        let id = format!("img_{}", self.next_id);
        self.next_id += 1;

        let stored = StoredImage {
            id: id.clone(),
            width: params.width,
            height: params.height,
            rgba: params.rgba,
            hwnd: params.hwnd,
            origin_screen_x: params.origin_screen_x,
            origin_screen_y: params.origin_screen_y,
            window_offset_x: params.window_offset_x,
            window_offset_y: params.window_offset_y,
            dpi: params.dpi,
            client_only: params.client_only,
            source: params.source,
            pid: params.pid,
            win_w: params.win_w,
            win_h: params.win_h,
            client_offset: params.client_offset,
        };
        let summary = stored.summary();
        self.total_bytes += stored.rgba.len();
        self.order.push_back(id.clone());
        self.images.insert(id, stored);
        Ok(summary)
    }
}

#[derive(Debug)]
pub struct ViewRegistry {
    next_id: u64,
    order: VecDeque<String>,
    views: HashMap<String, PreviewView>,
    pending_previews: Vec<(PreviewInfo, Option<Vec<u8>>)>,
    max_views: usize,
}

impl Default for ViewRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ViewRegistry {
    pub fn new() -> Self {
        Self::with_limit(MAX_PREVIEW_VIEWS)
    }

    pub fn with_limit(max_views: usize) -> Self {
        Self {
            next_id: 1,
            order: VecDeque::new(),
            views: HashMap::new(),
            pending_previews: Vec::new(),
            max_views: max_views.max(1),
        }
    }

    pub fn len(&self) -> usize {
        self.views.len()
    }

    pub fn is_empty(&self) -> bool {
        self.views.is_empty()
    }

    pub fn clear(&mut self) {
        self.order.clear();
        self.views.clear();
        self.pending_previews.clear();
    }

    pub fn get(&self, view_id: &str) -> AppResult<&PreviewView> {
        self.views.get(view_id).ok_or_else(|| {
            AppError::not_found(format!("Preview view '{view_id}' not found or evicted"))
        })
    }

    pub fn queue_preview(&mut self, info: PreviewInfo) {
        self.pending_previews.push((info, None));
    }

    pub fn take_pending_previews(&mut self) -> Vec<PreviewInfo> {
        std::mem::take(&mut self.pending_previews)
            .into_iter()
            .map(|(info, _)| info)
            .collect()
    }

    pub fn take_pending_previews_with_bytes(&mut self) -> Vec<(PreviewInfo, Option<Vec<u8>>)> {
        std::mem::take(&mut self.pending_previews)
    }

    pub fn clear_pending_previews(&mut self) {
        self.pending_previews.clear();
    }

    #[allow(clippy::too_many_arguments)]
    pub fn register_preview(
        &mut self,
        img: &StoredImage,
        roi_x: u32,
        roi_y: u32,
        src_w: u32,
        src_h: u32,
        out_w: u32,
        out_h: u32,
        path: String,
        summary: String,
        base64_png: Option<String>,
    ) -> AppResult<PreviewInfo> {
        self.register_preview_internal(
            img, roi_x, roi_y, src_w, src_h, out_w, out_h, path, summary, base64_png, None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn register_preview_with_png_bytes(
        &mut self,
        img: &StoredImage,
        roi_x: u32,
        roi_y: u32,
        src_w: u32,
        src_h: u32,
        out_w: u32,
        out_h: u32,
        path: String,
        summary: String,
        png_bytes: Vec<u8>,
    ) -> AppResult<PreviewInfo> {
        let cached = if self.pending_previews.len() < MAX_INLINE_IMAGES {
            Some(png_bytes)
        } else {
            None
        };
        self.register_preview_internal(
            img, roi_x, roi_y, src_w, src_h, out_w, out_h, path, summary, None, cached,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn register_preview_internal(
        &mut self,
        img: &StoredImage,
        roi_x: u32,
        roi_y: u32,
        src_w: u32,
        src_h: u32,
        out_w: u32,
        out_h: u32,
        path: String,
        summary: String,
        base64_png: Option<String>,
        png_bytes: Option<Vec<u8>>,
    ) -> AppResult<PreviewInfo> {
        if src_w == 0 || src_h == 0 || out_w == 0 || out_h == 0 {
            return Err(AppError::invalid_arg(
                "Preview source and output dimensions must be positive",
            ));
        }

        while self.views.len() >= self.max_views {
            if let Some(oldest_id) = self.order.pop_front() {
                self.views.remove(&oldest_id);
            } else {
                break;
            }
        }

        let view_id = format!("view_{}", self.next_id);
        self.next_id += 1;

        let src_win_x = img.window_offset_x.saturating_add(roi_x as i32);
        let src_win_y = img.window_offset_y.saturating_add(roi_y as i32);

        let view = PreviewView {
            view_id: view_id.clone(),
            img_id: img.id.clone(),
            hwnd: img.hwnd,
            pid: img.pid,
            win_w: img.win_w,
            win_h: img.win_h,
            client_offset: img.client_offset,
            dpi: img.dpi,
            source: img.source.clone(),
            src_win_x,
            src_win_y,
            src_w,
            src_h,
            out_w,
            out_h,
            path: path.clone(),
            summary: summary.clone(),
        };
        self.order.push_back(view_id.clone());
        self.views.insert(view_id.clone(), view);

        let inlined = base64_png.is_some();
        let info = PreviewInfo {
            view_id,
            img_id: img.id.clone(),
            path,
            width: out_w,
            height: out_h,
            hwnd: format_hwnd(img.hwnd),
            src_rect: [src_win_x, src_win_y, src_w as i32, src_h as i32],
            scale_x: out_w as f64 / src_w as f64,
            scale_y: out_h as f64 / src_h as f64,
            summary,
            base64_png,
            inlined,
            inline_omitted_reason: None,
            method: img.source.method.clone(),
            trusted_for_background: img.source.trusted_for_background,
        };
        self.pending_previews.push((info.clone(), png_bytes));
        Ok(info)
    }

    /// Inverse-maps preview coordinates `(px, py)` back to window-local physical `[phys_x, phys_y]`.
    pub fn view_to_physical(&self, view_id: &str, px: f64, py: f64) -> AppResult<[i32; 2]> {
        if !px.is_finite() || !py.is_finite() {
            return Err(AppError::invalid_arg(
                "Preview coordinates must be finite numbers",
            ));
        }
        let view = self.get(view_id)?;
        if view.src_w == 0 || view.src_h == 0 || view.out_w == 0 || view.out_h == 0 {
            return Err(AppError::internal("Preview view has zero dimensions"));
        }

        let max_x = view.src_win_x.saturating_add(view.src_w as i32 - 1);
        let max_y = view.src_win_y.saturating_add(view.src_h as i32 - 1);

        let phys_x = if view.out_w == view.src_w && view.out_h == view.src_h {
            view.src_win_x
                .saturating_add(px.round() as i32)
                .clamp(view.src_win_x, max_x)
        } else {
            let mapped =
                (((px + 0.5) * (view.src_w as f64) / (view.out_w as f64)) - 0.5).round() as i32;
            view.src_win_x
                .saturating_add(mapped)
                .clamp(view.src_win_x, max_x)
        };

        let phys_y = if view.out_w == view.src_w && view.out_h == view.src_h {
            view.src_win_y
                .saturating_add(py.round() as i32)
                .clamp(view.src_win_y, max_y)
        } else {
            let mapped =
                (((py + 0.5) * (view.src_h as f64) / (view.out_h as f64)) - 0.5).round() as i32;
            view.src_win_y
                .saturating_add(mapped)
                .clamp(view.src_win_y, max_y)
        };

        Ok([phys_x, phys_y])
    }

    /// Resolves `view_to_physical` while guarding that `view.hwnd == expected_hwnd`.
    pub fn view_to_physical_for_hwnd(
        &self,
        view_id: &str,
        expected_hwnd: isize,
        px: f64,
        py: f64,
    ) -> AppResult<[i32; 2]> {
        let view = self.get(view_id)?;
        if view.hwnd != expected_hwnd {
            return Err(AppError::guardrail(
                "view_hwnd_mismatch",
                format!(
                    "Preview view '{view_id}' belongs to hwnd {}, not {}",
                    format_hwnd(view.hwnd),
                    format_hwnd(expected_hwnd)
                ),
            ));
        }
        self.view_to_physical(view_id, px, py)
    }
}

/// Crops an existing stored image and registers the cropped region as a new `StoredImage`,
/// preserving `origin_screen_x/y` and `window_offset_x/y` deltas.
pub fn img_crop(
    store: &mut ImageRegistry,
    img_id: &str,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
) -> AppResult<StoredImageSummary> {
    if x < 0 || y < 0 {
        return Err(AppError::invalid_arg(format!(
            "Crop origin ({x}, {y}) must be non-negative"
        )));
    }
    let src = store.get(img_id)?;
    let rgba = crop_rgba_slice(&src.rgba, src.width, src.height, x as u32, y as u32, w, h)?;
    let params = NewImageParams {
        width: w,
        height: h,
        rgba,
        hwnd: src.hwnd,
        origin_screen_x: src.origin_screen_x.saturating_add(x),
        origin_screen_y: src.origin_screen_y.saturating_add(y),
        window_offset_x: src.window_offset_x.saturating_add(x),
        window_offset_y: src.window_offset_y.saturating_add(y),
        dpi: src.dpi,
        client_only: src.client_only,
        source: src.source.clone(),
        pid: src.pid,
        win_w: src.win_w,
        win_h: src.win_h,
        client_offset: src.client_offset,
    };
    store.insert(params)
}

/// Encodes raw top-down RGBA8 bytes into a lossless PNG byte buffer.
pub fn encode_rgba_png(rgba: &[u8], width: u32, height: u32) -> AppResult<Vec<u8>> {
    if width == 0 || height == 0 {
        return Err(AppError::invalid_arg("Cannot encode zero-sized PNG"));
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|p| p.checked_mul(4))
        .ok_or_else(|| AppError::invalid_arg("PNG dimensions overflow"))?;
    if rgba.len() != expected {
        return Err(AppError::invalid_arg(format!(
            "RGBA buffer length {} does not match {}x{}x4 ({expected})",
            rgba.len(),
            width,
            height
        )));
    }

    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder
            .write_header()
            .map_err(|e| AppError::internal(format!("PNG header error: {e}")))?;
        writer
            .write_image_data(rgba)
            .map_err(|e| AppError::internal(format!("PNG write error: {e}")))?;
    }
    Ok(out)
}

/// Writes raw top-down RGBA8 bytes to a PNG file on disk, creating parent directories if needed.
pub fn write_rgba_png_file(path: &Path, rgba: &[u8], width: u32, height: u32) -> AppResult<usize> {
    if width == 0 || height == 0 {
        return Err(AppError::invalid_arg("Cannot write zero-sized PNG"));
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|p| p.checked_mul(4))
        .ok_or_else(|| AppError::invalid_arg("PNG dimensions overflow"))?;
    if rgba.len() != expected {
        return Err(AppError::invalid_arg(format!(
            "RGBA buffer length {} does not match {}x{}x4 ({expected})",
            rgba.len(),
            width,
            height
        )));
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    let file = fs::File::create(path)?;
    let buf_writer = BufWriter::new(file);
    let mut encoder = png::Encoder::new(buf_writer, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder
        .write_header()
        .map_err(|e| AppError::internal(format!("PNG header error: {e}")))?;
    writer
        .write_image_data(rgba)
        .map_err(|e| AppError::internal(format!("PNG write error: {e}")))?;
    writer
        .finish()
        .map_err(|e| AppError::internal(format!("PNG finish error: {e}")))?;

    let meta = fs::metadata(path)?;
    Ok(meta.len() as usize)
}

fn write_png_bytes_file(path: &Path, png_bytes: &[u8], create_new: bool) -> AppResult<usize> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    let mut file = if create_new {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::AlreadyExists {
                    AppError::guardrail(
                        "file_exists",
                        format!("Export file '{}' already exists", path.display()),
                    )
                } else {
                    e.into()
                }
            })?
    } else {
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)?
    };
    file.write_all(png_bytes)?;
    Ok(png_bytes.len())
}

fn temp_image_dir() -> PathBuf {
    std::env::temp_dir().join("win-computer-use")
}

fn next_temp_png_path(prefix: &str) -> PathBuf {
    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    temp_image_dir().join(format!("{prefix}_{seq}.png"))
}

/// Saves a stored image losslessly to PNG on disk and returns `(path, width, height, bytes)`.
pub fn img_save(
    store: &ImageRegistry,
    img_id: &str,
    path: Option<&str>,
) -> AppResult<(String, u32, u32, usize)> {
    img_save_with_options(store, img_id, path, true, None, None)
}

pub fn img_save_with_options(
    store: &ImageRegistry,
    img_id: &str,
    path: Option<&str>,
    overwrite: bool,
    default_dir: Option<&Path>,
    allowed_roots: Option<&[PathBuf]>,
) -> AppResult<(String, u32, u32, usize)> {
    img_save_region_with_options(
        store,
        img_id,
        path,
        None,
        overwrite,
        default_dir,
        allowed_roots,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn img_save_region_with_options(
    store: &ImageRegistry,
    img_id: &str,
    path: Option<&str>,
    region: Option<Rect>,
    overwrite: bool,
    default_dir: Option<&Path>,
    allowed_roots: Option<&[PathBuf]>,
) -> AppResult<(String, u32, u32, usize)> {
    let img = store.get(img_id)?;
    let (out_path, create_new) = match path {
        Some(p) if !p.trim().is_empty() => {
            let roots = allowed_roots.unwrap_or(&[]);
            let validated = validate_png_export_path(Path::new(p), roots, overwrite)?;
            (validated, !overwrite)
        }
        _ => {
            let auto_path = match default_dir {
                Some(dir) => {
                    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
                    dir.join(format!("saved_{seq}.png"))
                }
                None => next_temp_png_path("saved"),
            };
            (auto_path, true)
        }
    };
    let (save_w, save_h, png_bytes) = if let Some(r) = region {
        let (rx, ry, rw, rh) = resolve_region(img.width, img.height, Some(r))?;
        let cropped = crop_rgba_slice(&img.rgba, img.width, img.height, rx, ry, rw, rh)?;
        let bytes = encode_rgba_png(&cropped, rw, rh)?;
        (rw, rh, bytes)
    } else {
        let bytes = encode_rgba_png(&img.rgba, img.width, img.height)?;
        (img.width, img.height, bytes)
    };
    let bytes = write_png_bytes_file(&out_path, &png_bytes, create_new)?;
    Ok((
        out_path.to_string_lossy().into_owned(),
        save_w,
        save_h,
        bytes,
    ))
}

/// Exports a preview PNG (optional ROI crop + bilinear downscale when `max(w, h) > max_dim`),
/// registers a `PreviewView`, queues the `PreviewInfo` for the turn, and returns it.
pub fn img_for_ai(
    store: &ImageRegistry,
    views: &mut ViewRegistry,
    img_id: &str,
    region: Option<Rect>,
    max_dim: u32,
    path: Option<&str>,
    summary: Option<&str>,
) -> AppResult<PreviewInfo> {
    img_for_ai_with_options(
        store, views, img_id, region, max_dim, path, summary, true, None, None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn img_for_ai_with_options(
    store: &ImageRegistry,
    views: &mut ViewRegistry,
    img_id: &str,
    region: Option<Rect>,
    max_dim: u32,
    path: Option<&str>,
    summary: Option<&str>,
    overwrite: bool,
    default_dir: Option<&Path>,
    allowed_roots: Option<&[PathBuf]>,
) -> AppResult<PreviewInfo> {
    if max_dim == 0 {
        return Err(AppError::invalid_arg("max_dim must be greater than 0"));
    }
    let img = store.get(img_id)?;
    let (rx, ry, rw, rh) = resolve_region(img.width, img.height, region)?;

    let roi_rgba: std::borrow::Cow<'_, [u8]> =
        if rx == 0 && ry == 0 && rw == img.width && rh == img.height {
            std::borrow::Cow::Borrowed(&img.rgba)
        } else {
            std::borrow::Cow::Owned(crop_rgba_slice(
                &img.rgba, img.width, img.height, rx, ry, rw, rh,
            )?)
        };

    let (out_w, out_h, out_rgba): (u32, u32, std::borrow::Cow<'_, [u8]>) = if rw.max(rh) > max_dim {
        let (dw, dh) = if rw >= rh {
            let scaled_h = ((rh as f64) * (max_dim as f64) / (rw as f64))
                .round()
                .max(1.0) as u32;
            (max_dim, scaled_h)
        } else {
            let scaled_w = ((rw as f64) * (max_dim as f64) / (rh as f64))
                .round()
                .max(1.0) as u32;
            (scaled_w, max_dim)
        };
        (
            dw,
            dh,
            std::borrow::Cow::Owned(bilinear_resize_rgba(&roi_rgba, rw, rh, dw, dh)),
        )
    } else {
        (rw, rh, roi_rgba)
    };

    let (out_path, create_new) = match path {
        Some(p) if !p.trim().is_empty() => {
            let roots = allowed_roots.unwrap_or(&[]);
            let validated = validate_png_export_path(Path::new(p), roots, overwrite)?;
            (validated, !overwrite)
        }
        _ => {
            let auto_path = match default_dir {
                Some(dir) => {
                    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
                    dir.join(format!("preview_{seq}.png"))
                }
                None => next_temp_png_path("preview"),
            };
            (auto_path, true)
        }
    };

    // Single-encode PNG: encode once, write to disk, and cache payload for inline base64.
    let png_bytes = encode_rgba_png(&out_rgba, out_w, out_h)?;
    let _bytes = write_png_bytes_file(&out_path, &png_bytes, create_new)?;

    let summary_text = summary
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("{} {}x{} preview ({}x{} src)", img.id, out_w, out_h, rw, rh));

    views.register_preview_with_png_bytes(
        img,
        rx,
        ry,
        rw,
        rh,
        out_w,
        out_h,
        out_path.to_string_lossy().into_owned(),
        summary_text,
        png_bytes,
    )
}

/// Encodes raw PNG file bytes into base64 string.
pub fn base64_png_from_bytes(png_bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(png_bytes)
}

/// Reads a PNG file from disk and encodes it as base64.
pub fn base64_png_from_path(path: &str) -> AppResult<String> {
    let bytes = fs::read(path)?;
    Ok(base64_png_from_bytes(&bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_params(w: u32, h: u32, val: u8) -> NewImageParams {
        NewImageParams {
            width: w,
            height: h,
            rgba: vec![val; (w * h * 4) as usize],
            hwnd: 0x1234,
            origin_screen_x: 100,
            origin_screen_y: 200,
            window_offset_x: 10,
            window_offset_y: 20,
            dpi: 144,
            client_only: false,
            ..Default::default()
        }
    }

    #[test]
    fn fifo_eviction_by_handle_cap_and_byte_cap() {
        let mut reg = ImageRegistry::with_limits(1024, 3);
        let s1 = reg.insert(make_params(4, 4, 1)).unwrap(); // 64 bytes
        let s2 = reg.insert(make_params(4, 4, 2)).unwrap(); // 64 bytes
        let s3 = reg.insert(make_params(4, 4, 3)).unwrap(); // 64 bytes
        assert_eq!(reg.len(), 3);
        assert_eq!(reg.total_bytes(), 192);

        let s4 = reg.insert(make_params(4, 4, 4)).unwrap(); // evicts s1
        assert_eq!(reg.len(), 3);
        assert!(reg.get(&s1.img_id).is_err());
        assert!(reg.get(&s2.img_id).is_ok());
        assert!(reg.get(&s3.img_id).is_ok());
        assert!(reg.get(&s4.img_id).is_ok());

        // Byte cap eviction: 16x16x4 = 1024 bytes -> evicts all previous
        let s5 = reg.insert(make_params(16, 16, 5)).unwrap();
        assert_eq!(reg.len(), 1);
        assert_eq!(reg.total_bytes(), 1024);
        assert!(reg.get(&s2.img_id).is_err());
        assert!(reg.get(&s5.img_id).is_ok());
    }

    #[test]
    fn view_to_physical_identity_and_scaled_roundtrip() {
        let mut store = ImageRegistry::new();
        let mut views = ViewRegistry::new();

        // 1:1 identity with window offset
        let s1 = store.insert(make_params(100, 80, 77)).unwrap();
        let img = store.get(&s1.img_id).unwrap().clone();
        let temp1 = temp_image_dir().join("test_v2p_1.png");
        let p1 = views
            .register_preview(
                &img,
                5,
                6,
                50,
                40,
                50,
                40,
                temp1.to_string_lossy().into_owned(),
                "1:1".into(),
                None,
            )
            .unwrap();
        // src_win_x = 10 + 5 = 15, src_win_y = 20 + 6 = 26
        assert_eq!(
            views.view_to_physical(&p1.view_id, 0.0, 0.0).unwrap(),
            [15, 26]
        );
        assert_eq!(
            views.view_to_physical(&p1.view_id, 25.0, 19.0).unwrap(),
            [40, 45]
        );
        assert_eq!(
            views.view_to_physical(&p1.view_id, 49.0, 39.0).unwrap(),
            [64, 65]
        );

        // 0.5x downscale (200x100 -> 100x50)
        let s2 = store.insert(make_params(200, 100, 88)).unwrap();
        let img2 = store.get(&s2.img_id).unwrap().clone();
        let p2 = views
            .register_preview(
                &img2,
                0,
                0,
                200,
                100,
                100,
                50,
                temp1.to_string_lossy().into_owned(),
                "0.5x".into(),
                None,
            )
            .unwrap();
        // Center of preview pixel (50, 25) -> 50.5*2 - 0.5 = 100.5 -> rounds to 101 (+ offset 10 = 111)
        let [mx, my] = views.view_to_physical(&p2.view_id, 0.0, 0.0).unwrap();
        assert!((mx - 10).abs() <= 1);
        assert!((my - 20).abs() <= 1);
        let [cx, cy] = views.view_to_physical(&p2.view_id, 99.0, 49.0).unwrap();
        assert!((cx - (10 + 199)).abs() <= 1);
        assert!((cy - (20 + 99)).abs() <= 1);

        // Guardrail mismatch
        assert!(
            views
                .view_to_physical_for_hwnd(&p2.view_id, 0x9999, 10.0, 10.0)
                .is_err()
        );
    }

    #[test]
    fn img_crop_save_and_for_ai_roundtrip() {
        let mut store = ImageRegistry::new();
        let mut views = ViewRegistry::new();

        let s = store.insert(make_params(300, 200, 128)).unwrap();
        let cropped = img_crop(&mut store, &s.img_id, 50, 40, 200, 120).unwrap();
        assert_eq!(cropped.width, 200);
        assert_eq!(cropped.height, 120);
        assert_eq!(cropped.origin_screen_x, 150);
        assert_eq!(cropped.origin_screen_y, 240);
        assert_eq!(cropped.window_offset_x, 60);
        assert_eq!(cropped.window_offset_y, 60);

        let saved_path = std::env::temp_dir().join("win-computer-use-test-save.png");
        let (path_str, w, h, bytes) =
            img_save(&store, &cropped.img_id, Some(saved_path.to_str().unwrap())).unwrap();
        assert_eq!(w, 200);
        assert_eq!(h, 120);
        assert!(bytes > 0);
        assert!(Path::new(&path_str).exists());
        let b64 = base64_png_from_path(&path_str).unwrap();
        assert!(!b64.is_empty());
        let _ = fs::remove_file(&saved_path);

        let preview_path = std::env::temp_dir().join("win-computer-use-test-preview.png");
        let preview = img_for_ai(
            &store,
            &mut views,
            &cropped.img_id,
            Some(Rect::new(20, 10, 160, 80)),
            80,
            Some(preview_path.to_str().unwrap()),
            Some("ROI preview"),
        )
        .unwrap();
        assert_eq!(preview.width, 80);
        assert_eq!(preview.height, 40);
        assert_eq!(preview.src_rect, [80, 70, 160, 80]);
        assert!((preview.scale_x - 0.5).abs() < 1e-6);
        assert!(Path::new(&preview.path).exists());
        let pending = views.take_pending_previews();
        assert_eq!(pending.len(), 1);
        assert!(views.take_pending_previews().is_empty());
        let _ = fs::remove_file(&preview_path);
    }
}
