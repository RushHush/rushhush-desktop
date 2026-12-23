//! Cross-platform OS shared memory frame ring (`plugin_shm`).
//!
//! Used by V2 high-throughput sidecar plugins (e.g. `rushhush-plugin-screenshare`) to transfer
//! raw RGBA/BGRA video frames to the desktop renderer without pushing multi-megabyte bitmaps
//! over control IPC pipes/sockets:
//!
//! - **Windows**: pagefile-backed named section in `Local\` (`CreateFileMappingW` /
//!   `OpenFileMappingW` / `MapViewOfFile` / `VirtualQuery`). The kernel automatically reclaims
//!   the mapping when all handles close (even on hard process kill), leaving zero temp files.
//! - **Unix (Linux / macOS)**: `O_CREAT | O_EXCL` file under `$XDG_RUNTIME_DIR` (falling back
//!   to `/tmp`) with strict `0600` permissions, `O_NOFOLLOW` + owner UID verification on open,
//!   `memmap2::MmapRaw` shared mapping, and automatic `unlink` on writer `Drop`.
//! - **Concurrency & Memory Safety**:
//!   - Double-buffered (or up to `MAX_SHM_SLOTS`) ring slots guarded by an atomic 64-bit
//!     seqlock (`even` = stable, `odd` = write in progress).
//!   - All shared-memory reads and writes go through raw atomic word/byte loads & stores
//!     (`AtomicU64` / `AtomicU8`), avoiding Rust `&mut [u8]` aliasing UB across processes.
//!   - The host maps shared memory **read-only** (`FILE_MAP_READ` on Windows,
//!     `map_raw_read_only` on Unix) and re-validates every header/slot dimension against
//!     hard caps before copying a single pixel.

use std::io;
use std::sync::atomic::{fence, AtomicU32, AtomicU64, AtomicU8, Ordering};

use crate::plugin_ipc::{
    sanitize_shm_name, ShmPixelFormat, MAX_SHM_FRAME_BYTES, MAX_SHM_HEIGHT, MAX_SHM_SLOTS,
    MAX_SHM_WIDTH, SHM_NAME_PREFIX,
};

pub const SHM_MAGIC: [u8; 8] = *b"RHSHMF01";
pub const SHM_VERSION: u32 = 1;
pub const DEFAULT_SHM_SLOTS: u32 = 2;
pub const SHM_RING_HEADER_SIZE: usize = 64;
pub const SHM_SLOT_HEADER_SIZE: usize = 64;
/// Upper bound on total mapped shared-memory segment size (256 MiB across all slots).
pub const MAX_SHM_TOTAL_BYTES: usize = 256 * 1024 * 1024;
const MAX_SEQLOCK_RETRIES: usize = 64;

const fn align64(n: usize) -> Option<usize> {
    match n.checked_add(63) {
        Some(v) => Some(v & !63),
        None => None,
    }
}

/// Generates a unique, sanitized OS shared-memory segment name (`rushhush-shm-<pid>-<tag>-<hex>`).
pub fn generate_shm_name(tag: &str) -> String {
    let safe_tag: String = tag
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(20)
        .collect();
    let tag_part = if safe_tag.is_empty() {
        "frame"
    } else {
        safe_tag.as_str()
    };
    let mut nonce = [0u8; 8];
    getrandom::getrandom(&mut nonce).expect("OS CSPRNG unavailable");
    let name = format!(
        "{SHM_NAME_PREFIX}{}-{tag_part}-{}",
        std::process::id(),
        hex::encode(nonce)
    );
    debug_assert!(sanitize_shm_name(&name));
    name
}

/// Validated geometry of a shared-memory frame ring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShmRingLayout {
    pub slot_count: u32,
    pub max_width: u32,
    pub max_height: u32,
    pub slot_capacity: usize,
    pub slot_stride_bytes: usize,
    pub total_bytes: usize,
}

impl ShmRingLayout {
    pub fn compute(slot_count: u32, max_width: u32, max_height: u32) -> io::Result<Self> {
        if !(1..=MAX_SHM_SLOTS).contains(&slot_count) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("slot_count {slot_count} outside 1..={MAX_SHM_SLOTS}"),
            ));
        }
        if max_width == 0 || max_width > MAX_SHM_WIDTH {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("max_width {max_width} outside 1..={MAX_SHM_WIDTH}"),
            ));
        }
        if max_height == 0 || max_height > MAX_SHM_HEIGHT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("max_height {max_height} outside 1..={MAX_SHM_HEIGHT}"),
            ));
        }
        let slot_capacity = (max_width as usize)
            .checked_mul(max_height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "SHM slot capacity overflow")
            })?;
        if slot_capacity == 0 || slot_capacity > MAX_SHM_FRAME_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("SHM slot capacity {slot_capacity} exceeds cap {MAX_SHM_FRAME_BYTES}"),
            ));
        }
        Self::from_explicit(slot_count, max_width, max_height, slot_capacity)
    }

    fn from_explicit(
        slot_count: u32,
        max_width: u32,
        max_height: u32,
        slot_capacity: usize,
    ) -> io::Result<Self> {
        if !(1..=MAX_SHM_SLOTS).contains(&slot_count)
            || max_width == 0
            || max_width > MAX_SHM_WIDTH
            || max_height == 0
            || max_height > MAX_SHM_HEIGHT
            || slot_capacity == 0
            || slot_capacity > MAX_SHM_FRAME_BYTES
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid SHM ring header parameters",
            ));
        }
        let raw_slot = SHM_SLOT_HEADER_SIZE
            .checked_add(slot_capacity)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "SHM slot size overflow"))?;
        let slot_stride_bytes = align64(raw_slot).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "SHM slot alignment overflow")
        })?;
        let total_bytes = (slot_count as usize)
            .checked_mul(slot_stride_bytes)
            .and_then(|n| n.checked_add(SHM_RING_HEADER_SIZE))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "SHM total size overflow"))?;
        if total_bytes > MAX_SHM_TOTAL_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("SHM total size {total_bytes} exceeds cap {MAX_SHM_TOTAL_BYTES}"),
            ));
        }
        Ok(Self {
            slot_count,
            max_width,
            max_height,
            slot_capacity,
            slot_stride_bytes,
            total_bytes,
        })
    }

    pub fn slot_offset(&self, slot_id: u32) -> io::Result<usize> {
        if slot_id >= self.slot_count {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("slot_id {slot_id} >= slot_count {}", self.slot_count),
            ));
        }
        Ok(SHM_RING_HEADER_SIZE + (slot_id as usize) * self.slot_stride_bytes)
    }
}

/// Consistent, untorn RGBA8 frame snapshot read from a shared-memory slot, ready to hand directly
/// to `iced::widget::image::Handle::from_rgba(width, height, rgba)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShmRgbaSnapshot {
    pub width: u32,
    pub height: u32,
    pub seq: u64,
    pub slot_id: u32,
    pub rgba: Vec<u8>,
}

// ---------------------------------------------------------------------------
// Low-level atomic shared-memory helpers (zero `&mut [u8]` cross-process UB)
// ---------------------------------------------------------------------------

#[inline]
unsafe fn atomic_u32_at<'a>(base: *const u8, offset: usize) -> &'a AtomicU32 {
    debug_assert_eq!((base as usize + offset) % std::mem::align_of::<AtomicU32>(), 0);
    &*(base.add(offset) as *const AtomicU32)
}

#[inline]
unsafe fn atomic_u64_at<'a>(base: *const u8, offset: usize) -> &'a AtomicU64 {
    debug_assert_eq!((base as usize + offset) % std::mem::align_of::<AtomicU64>(), 0);
    &*(base.add(offset) as *const AtomicU64)
}

unsafe fn copy_to_shm_atomic(src: &[u8], dst: *mut u8) {
    let mut i = 0usize;
    let len = src.len();
    if (dst as usize) % 8 == 0 {
        while i + 8 <= len {
            let word = u64::from_ne_bytes([
                src[i],
                src[i + 1],
                src[i + 2],
                src[i + 3],
                src[i + 4],
                src[i + 5],
                src[i + 6],
                src[i + 7],
            ]);
            let cell = &*(dst.add(i) as *const AtomicU64);
            cell.store(word, Ordering::Relaxed);
            i += 8;
        }
    }
    while i < len {
        let cell = &*(dst.add(i) as *const AtomicU8);
        cell.store(src[i], Ordering::Relaxed);
        i += 1;
    }
}

unsafe fn copy_from_shm_atomic(src: *const u8, dst: &mut [u8]) {
    let mut i = 0usize;
    let len = dst.len();
    if (src as usize) % 8 == 0 {
        while i + 8 <= len {
            let cell = &*(src.add(i) as *const AtomicU64);
            let word = cell.load(Ordering::Relaxed).to_ne_bytes();
            dst[i..i + 8].copy_from_slice(&word);
            i += 8;
        }
    }
    while i < len {
        let cell = &*(src.add(i) as *const AtomicU8);
        dst[i] = cell.load(Ordering::Relaxed);
        i += 1;
    }
}

// ---------------------------------------------------------------------------
// OS Shared Memory Backend (Windows Named Section / Unix chmod-0600 mmap)
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod os_backend {
    use super::*;
    use std::ffi::c_void;

    const INVALID_HANDLE_VALUE: *mut c_void = -1isize as *mut c_void;
    const PAGE_READWRITE: u32 = 0x04;
    const FILE_MAP_WRITE: u32 = 0x0002;
    const FILE_MAP_READ: u32 = 0x0004;
    const ERROR_ALREADY_EXISTS: u32 = 183;

    #[repr(C)]
    struct MemoryBasicInformation {
        base_address: *mut c_void,
        allocation_base: *mut c_void,
        allocation_protect: u32,
        #[cfg(target_pointer_width = "64")]
        partition_id: u16,
        region_size: usize,
        state: u32,
        protect: u32,
        type_: u32,
    }

    #[cfg(target_pointer_width = "64")]
    const _: () = assert!(std::mem::size_of::<MemoryBasicInformation>() == 48);
    #[cfg(target_pointer_width = "32")]
    const _: () = assert!(std::mem::size_of::<MemoryBasicInformation>() == 28);

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateFileMappingW(
            h_file: *mut c_void,
            lp_file_mapping_attributes: *const c_void,
            fl_protect: u32,
            dw_maximum_size_high: u32,
            dw_maximum_size_low: u32,
            lp_name: *const u16,
        ) -> *mut c_void;
        fn OpenFileMappingW(
            dw_desired_access: u32,
            b_inherit_handle: i32,
            lp_name: *const u16,
        ) -> *mut c_void;
        fn MapViewOfFile(
            h_file_mapping_object: *mut c_void,
            dw_desired_access: u32,
            dw_file_offset_high: u32,
            dw_file_offset_low: u32,
            dw_number_of_bytes_to_map: usize,
        ) -> *mut c_void;
        fn UnmapViewOfFile(lp_base_address: *const c_void) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
        fn GetLastError() -> u32;
        fn VirtualQuery(
            lp_address: *const c_void,
            lp_buffer: *mut MemoryBasicInformation,
            dw_length: usize,
        ) -> usize;
    }

    fn wide_local_name(shm_name: &str) -> Vec<u16> {
        format!("Local\\{shm_name}")
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect()
    }

    pub struct OsShmMapping {
        handle: *mut c_void,
        ptr: *mut u8,
        len: usize,
    }

    // SAFETY: The mapped virtual address range is process-global and synchronized via atomics.
    unsafe impl Send for OsShmMapping {}
    unsafe impl Sync for OsShmMapping {}

    impl OsShmMapping {
        pub fn create(shm_name: &str, total_bytes: usize) -> io::Result<Self> {
            let wide = wide_local_name(shm_name);
            let size_u64 = total_bytes as u64;
            let high = (size_u64 >> 32) as u32;
            let low = (size_u64 & 0xFFFF_FFFF) as u32;
            // SAFETY: Valid Win32 API call with NUL-terminated UTF-16 name and non-zero size.
            let handle = unsafe {
                CreateFileMappingW(
                    INVALID_HANDLE_VALUE,
                    std::ptr::null(),
                    PAGE_READWRITE,
                    high,
                    low,
                    wide.as_ptr(),
                )
            };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            // Reject pre-existing mapping names to prevent squatting attacks.
            if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
                unsafe {
                    CloseHandle(handle);
                }
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("SHM mapping '{shm_name}' already exists"),
                ));
            }
            let view = unsafe {
                MapViewOfFile(handle, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, total_bytes)
            };
            if view.is_null() {
                let err = io::Error::last_os_error();
                unsafe {
                    CloseHandle(handle);
                }
                return Err(err);
            }
            Ok(Self {
                handle,
                ptr: view as *mut u8,
                len: total_bytes,
            })
        }

        pub fn open_readonly(shm_name: &str) -> io::Result<Self> {
            let wide = wide_local_name(shm_name);
            // SAFETY: Valid Win32 API call opening read-only view of an existing Local\ section.
            let handle = unsafe { OpenFileMappingW(FILE_MAP_READ, 0, wide.as_ptr()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let view = unsafe { MapViewOfFile(handle, FILE_MAP_READ, 0, 0, 0) };
            if view.is_null() {
                let err = io::Error::last_os_error();
                unsafe {
                    CloseHandle(handle);
                }
                return Err(err);
            }
            let mut mbi = std::mem::MaybeUninit::<MemoryBasicInformation>::zeroed();
            let queried = unsafe {
                VirtualQuery(
                    view,
                    mbi.as_mut_ptr(),
                    std::mem::size_of::<MemoryBasicInformation>(),
                )
            };
            if queried == 0 {
                let err = io::Error::last_os_error();
                unsafe {
                    UnmapViewOfFile(view);
                    CloseHandle(handle);
                }
                return Err(err);
            }
            let region_size = unsafe { mbi.assume_init().region_size };
            if region_size < SHM_RING_HEADER_SIZE || region_size > MAX_SHM_TOTAL_BYTES + 65_536 {
                unsafe {
                    UnmapViewOfFile(view);
                    CloseHandle(handle);
                }
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("SHM mapped region size {region_size} out of bounds"),
                ));
            }
            Ok(Self {
                handle,
                ptr: view as *mut u8,
                len: region_size,
            })
        }

        pub fn as_ptr(&self) -> *const u8 {
            self.ptr as *const u8
        }

        pub fn as_mut_ptr(&self) -> *mut u8 {
            self.ptr
        }

        pub fn len(&self) -> usize {
            self.len
        }
    }

    impl Drop for OsShmMapping {
        fn drop(&mut self) {
            // SAFETY: `self.ptr` and `self.handle` are owned by `self` and closed exactly once.
            unsafe {
                if !self.ptr.is_null() {
                    UnmapViewOfFile(self.ptr as *const c_void);
                }
                if !self.handle.is_null() {
                    CloseHandle(self.handle);
                }
            }
        }
    }
}

#[cfg(unix)]
mod os_backend {
    use super::*;
    use std::fs::OpenOptions;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::path::PathBuf;

    use memmap2::{MmapOptions, MmapRaw};

    pub fn unix_shm_path(shm_name: &str) -> PathBuf {
        let dir = std::env::var("XDG_RUNTIME_DIR")
            .ok()
            .filter(|s| !s.is_empty() && std::path::Path::new(s).is_dir())
            .unwrap_or_else(|| "/tmp".to_string());
        PathBuf::from(dir).join(format!("{shm_name}.shm"))
    }

    pub struct OsShmMapping {
        mmap: MmapRaw,
        unlink_path: Option<PathBuf>,
    }

    impl OsShmMapping {
        pub fn create(shm_name: &str, total_bytes: usize) -> io::Result<Self> {
            let path = unix_shm_path(shm_name);
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&path)?;
            if let Err(e) = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            {
                let _ = std::fs::remove_file(&path);
                return Err(e);
            }
            if let Err(e) = file.set_len(total_bytes as u64) {
                let _ = std::fs::remove_file(&path);
                return Err(e);
            }
            let mmap = match MmapOptions::new().len(total_bytes).map_raw(&file) {
                Ok(m) => m,
                Err(e) => {
                    let _ = std::fs::remove_file(&path);
                    return Err(e);
                }
            };
            Ok(Self {
                mmap,
                unlink_path: Some(path),
            })
        }

        pub fn open_readonly(shm_name: &str) -> io::Result<Self> {
            let path = unix_shm_path(shm_name);
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&path)?;
            let meta = file.metadata()?;
            if !meta.file_type().is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "SHM path is not a regular file",
                ));
            }
            let euid = unsafe { libc::geteuid() };
            if meta.uid() != euid {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "SHM file owner does not match current user",
                ));
            }
            if (meta.mode() & 0o077) != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "SHM file permissions are wider than 0600",
                ));
            }
            let file_len = usize::try_from(meta.len()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "SHM file size overflow")
            })?;
            if file_len < SHM_RING_HEADER_SIZE || file_len > MAX_SHM_TOTAL_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("SHM file size {file_len} out of bounds"),
                ));
            }
            let mmap = MmapOptions::new().len(file_len).map_raw_read_only(&file)?;
            Ok(Self {
                mmap,
                unlink_path: None,
            })
        }

        pub fn as_ptr(&self) -> *const u8 {
            self.mmap.as_ptr()
        }

        pub fn as_mut_ptr(&self) -> *mut u8 {
            self.mmap.as_mut_ptr()
        }

        pub fn len(&self) -> usize {
            self.mmap.len()
        }
    }

    impl Drop for OsShmMapping {
        fn drop(&mut self) {
            if let Some(path) = self.unlink_path.take() {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

/// Exposed for Unix tests verifying clean unlink on `ShmRingWriter::drop`.
#[cfg(unix)]
pub fn unix_shm_file_path(shm_name: &str) -> std::path::PathBuf {
    os_backend::unix_shm_path(shm_name)
}

// ---------------------------------------------------------------------------
// Writer (Sidecar / Producer)
// ---------------------------------------------------------------------------

/// Owning writer handle for an OS shared-memory RGBA/BGRA frame ring.
pub struct ShmRingWriter {
    name: String,
    layout: ShmRingLayout,
    mapping: os_backend::OsShmMapping,
    next_seq: u64,
}

impl ShmRingWriter {
    /// Creates a new shared-memory ring with `slot_count` buffers (recommended: `2`).
    pub fn create(
        shm_name: impl Into<String>,
        slot_count: u32,
        max_width: u32,
        max_height: u32,
    ) -> io::Result<Self> {
        let name = shm_name.into();
        if !sanitize_shm_name(&name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid SHM name: {name:?}"),
            ));
        }
        let layout = ShmRingLayout::compute(slot_count, max_width, max_height)?;
        let mapping = os_backend::OsShmMapping::create(&name, layout.total_bytes)?;

        // Initialize 64-byte ring header and zero slot headers atomically.
        unsafe {
            let base = mapping.as_mut_ptr();
            copy_to_shm_atomic(&SHM_MAGIC, base);
            atomic_u32_at(base, 8).store(SHM_VERSION, Ordering::Relaxed);
            atomic_u32_at(base, 12).store(layout.slot_count, Ordering::Relaxed);
            atomic_u32_at(base, 16).store(layout.max_width, Ordering::Relaxed);
            atomic_u32_at(base, 20).store(layout.max_height, Ordering::Relaxed);
            atomic_u64_at(base, 24).store(layout.slot_capacity as u64, Ordering::Relaxed);
            atomic_u64_at(base, 32).store(0, Ordering::Relaxed);
            for slot_id in 0..layout.slot_count {
                let off = layout.slot_offset(slot_id)?;
                atomic_u64_at(base, off).store(0, Ordering::Relaxed);
                atomic_u32_at(base, off + 8).store(0, Ordering::Relaxed);
                atomic_u32_at(base, off + 12).store(0, Ordering::Relaxed);
                atomic_u32_at(base, off + 16).store(0, Ordering::Relaxed);
                atomic_u32_at(base, off + 20).store(0, Ordering::Relaxed);
                atomic_u64_at(base, off + 24).store(0, Ordering::Relaxed);
            }
            fence(Ordering::Release);
        }

        Ok(Self {
            name,
            layout,
            mapping,
            next_seq: 0,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn layout(&self) -> ShmRingLayout {
        self.layout
    }

    /// Writes a frame into the next ring slot (`(seq - 1) % slot_count`) guarded by the slot
    /// seqlock. Returns `(slot_id, seq)` suitable for sending in `FrameKind::ShmFrame (9)`.
    pub fn write_next_frame(
        &mut self,
        width: u32,
        height: u32,
        stride: u32,
        pixel_format: ShmPixelFormat,
        pixels: &[u8],
    ) -> io::Result<(u32, u64)> {
        let next_seq = self.next_seq.saturating_add(1);
        let slot_id = ((next_seq - 1) % (self.layout.slot_count as u64)) as u32;
        self.write_slot(slot_id, next_seq, width, height, stride, pixel_format, pixels)?;
        self.next_seq = next_seq;
        Ok((slot_id, next_seq))
    }

    /// Writes a frame into a specific `slot_id` under seqlock protection.
    pub fn write_slot(
        &mut self,
        slot_id: u32,
        frame_seq: u64,
        width: u32,
        height: u32,
        stride: u32,
        pixel_format: ShmPixelFormat,
        pixels: &[u8],
    ) -> io::Result<()> {
        if width == 0 || width > self.layout.max_width || height == 0 || height > self.layout.max_height
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "frame dimensions {width}x{height} exceed ring max {}x{}",
                    self.layout.max_width, self.layout.max_height
                ),
            ));
        }
        let bpp = pixel_format.bytes_per_pixel();
        let min_stride = width.checked_mul(bpp).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "frame stride overflow")
        })?;
        if stride < min_stride || stride % bpp != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid stride {stride} for width {width}"),
            ));
        }
        let byte_len = (stride as usize)
            .checked_mul(height as usize)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "frame byte size overflow"))?;
        if byte_len > self.layout.slot_capacity {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "frame byte size {byte_len} exceeds slot capacity {}",
                    self.layout.slot_capacity
                ),
            ));
        }
        if pixels.len() < byte_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "pixel buffer len {} smaller than required {byte_len}",
                    pixels.len()
                ),
            ));
        }

        let slot_off = self.layout.slot_offset(slot_id)?;
        let base = self.mapping.as_mut_ptr();

        // SAFETY: `slot_off + SHM_SLOT_HEADER_SIZE + byte_len <= self.layout.total_bytes == self.mapping.len()`.
        unsafe {
            let seqlock = atomic_u64_at(base, slot_off);
            let cur = seqlock.load(Ordering::Relaxed);
            let odd = if cur & 1 == 0 {
                cur.wrapping_add(1)
            } else {
                cur
            };
            // Mark slot as actively mutating before any payload byte changes.
            seqlock.store(odd, Ordering::Release);
            fence(Ordering::SeqCst);

            atomic_u32_at(base, slot_off + 8).store(width, Ordering::Relaxed);
            atomic_u32_at(base, slot_off + 12).store(height, Ordering::Relaxed);
            atomic_u32_at(base, slot_off + 16).store(stride, Ordering::Relaxed);
            atomic_u32_at(base, slot_off + 20).store(pixel_format.to_u32(), Ordering::Relaxed);
            atomic_u64_at(base, slot_off + 24).store(frame_seq, Ordering::Relaxed);

            let dst_pixels = base.add(slot_off + SHM_SLOT_HEADER_SIZE);
            copy_to_shm_atomic(&pixels[..byte_len], dst_pixels);

            // Publish complete frame: all writes above must happen-before the even seqlock store.
            fence(Ordering::Release);
            seqlock.store(odd.wrapping_add(1), Ordering::Release);
            atomic_u64_at(base, 32).store(frame_seq, Ordering::Release);
        }

        Ok(())
    }

    /// Test-only helper that leaves a slot's seqlock odd to verify reader torn-read rejection.
    #[cfg(test)]
    fn force_odd_seqlock_for_test(&mut self, slot_id: u32) {
        let off = self.layout.slot_offset(slot_id).unwrap();
        unsafe {
            let sl = atomic_u64_at(self.mapping.as_ptr(), off);
            let cur = sl.load(Ordering::Relaxed);
            sl.store(cur | 1, Ordering::Release);
        }
    }
}

// ---------------------------------------------------------------------------
// Reader (Host / Consumer — mapped Read-Only!)
// ---------------------------------------------------------------------------

/// Read-only consumer view of an OS shared-memory RGBA/BGRA frame ring.
pub struct ShmRingReader {
    name: String,
    layout: ShmRingLayout,
    mapping: os_backend::OsShmMapping,
}

impl ShmRingReader {
    /// Opens an existing shared-memory ring read-only and strictly validates its header & bounds.
    pub fn open(shm_name: &str) -> io::Result<Self> {
        if !sanitize_shm_name(shm_name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid SHM name: {shm_name:?}"),
            ));
        }
        let mapping = os_backend::OsShmMapping::open_readonly(shm_name)?;
        if mapping.len() < SHM_RING_HEADER_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "SHM mapping smaller than ring header",
            ));
        }

        let base = mapping.as_ptr();
        let mut magic = [0u8; 8];
        let (version, slot_count, max_width, max_height, slot_capacity_u64) = unsafe {
            fence(Ordering::Acquire);
            copy_from_shm_atomic(base, &mut magic);
            (
                atomic_u32_at(base, 8).load(Ordering::Relaxed),
                atomic_u32_at(base, 12).load(Ordering::Relaxed),
                atomic_u32_at(base, 16).load(Ordering::Relaxed),
                atomic_u32_at(base, 20).load(Ordering::Relaxed),
                atomic_u64_at(base, 24).load(Ordering::Relaxed),
            )
        };
        if magic != SHM_MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "SHM magic header mismatch",
            ));
        }
        if version != SHM_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unsupported SHM ring version {version}"),
            ));
        }
        let slot_capacity = usize::try_from(slot_capacity_u64).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "SHM slot_capacity overflow")
        })?;
        let layout = ShmRingLayout::from_explicit(slot_count, max_width, max_height, slot_capacity)?;
        if layout.total_bytes > mapping.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "SHM header requires {} bytes, but OS mapping is only {} bytes",
                    layout.total_bytes,
                    mapping.len()
                ),
            ));
        }

        Ok(Self {
            name: shm_name.to_string(),
            layout,
            mapping,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn layout(&self) -> ShmRingLayout {
        self.layout
    }

    pub fn latest_seq(&self) -> u64 {
        unsafe { atomic_u64_at(self.mapping.as_ptr(), 32).load(Ordering::Acquire) }
    }

    /// Reads an untorn RGBA8 snapshot from `slot_id` using the slot's seqlock.
    ///
    /// Automatically handles row-stride unpadding and BGRA8 -> RGBA8 channel swizzling so the
    /// returned `rgba` buffer is always tightly packed (`width * height * 4` bytes).
    pub fn read_slot_rgba(&self, slot_id: u32) -> io::Result<ShmRgbaSnapshot> {
        let slot_off = self.layout.slot_offset(slot_id)?;
        let base = self.mapping.as_ptr();
        let mut raw_scratch: Vec<u8> = Vec::new();

        for attempt in 0..MAX_SEQLOCK_RETRIES {
            let seq1 = unsafe { atomic_u64_at(base, slot_off).load(Ordering::Acquire) };
            if seq1 == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "SHM slot has no published frame yet",
                ));
            }
            if (seq1 & 1) != 0 {
                if attempt < 8 {
                    std::hint::spin_loop();
                } else {
                    std::thread::yield_now();
                }
                continue;
            }

            let (width, height, stride, fmt_raw, frame_seq) = unsafe {
                (
                    atomic_u32_at(base, slot_off + 8).load(Ordering::Relaxed),
                    atomic_u32_at(base, slot_off + 12).load(Ordering::Relaxed),
                    atomic_u32_at(base, slot_off + 16).load(Ordering::Relaxed),
                    atomic_u32_at(base, slot_off + 20).load(Ordering::Relaxed),
                    atomic_u64_at(base, slot_off + 24).load(Ordering::Relaxed),
                )
            };

            let format = match ShmPixelFormat::try_from_u32(fmt_raw) {
                Ok(f) => f,
                Err(_) => {
                    // Could be a mid-write torn metadata read; check seqlock before failing.
                    fence(Ordering::Acquire);
                    let seq_check = unsafe { atomic_u64_at(base, slot_off).load(Ordering::Acquire) };
                    if seq_check != seq1 {
                        continue;
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("invalid pixel format {fmt_raw} in SHM slot"),
                    ));
                }
            };

            // Strictly validate dimensions & stride against ring layout BEFORE copying pixels.
            let bpp = format.bytes_per_pixel();
            let valid_bounds = width > 0
                && width <= self.layout.max_width
                && height > 0
                && height <= self.layout.max_height
                && stride % bpp == 0
                && width
                    .checked_mul(bpp)
                    .map(|min_s| stride >= min_s)
                    .unwrap_or(false);
            let byte_len = (stride as usize).checked_mul(height as usize);
            let valid_size = valid_bounds
                && matches!(byte_len, Some(n) if n > 0 && n <= self.layout.slot_capacity);

            if !valid_size {
                fence(Ordering::Acquire);
                let seq_check = unsafe { atomic_u64_at(base, slot_off).load(Ordering::Acquire) };
                if seq_check != seq1 {
                    continue;
                }
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "SHM slot metadata out of bounds: {width}x{height} stride={stride} (cap={})",
                        self.layout.slot_capacity
                    ),
                ));
            }
            let byte_len = byte_len.unwrap();

            raw_scratch.resize(byte_len, 0);
            unsafe {
                let src_pixels = base.add(slot_off + SHM_SLOT_HEADER_SIZE);
                copy_from_shm_atomic(src_pixels, &mut raw_scratch);
            }

            fence(Ordering::Acquire);
            let seq2 = unsafe { atomic_u64_at(base, slot_off).load(Ordering::Acquire) };
            if seq1 == seq2 {
                let rgba = pack_to_tight_rgba(raw_scratch, width, height, stride, format)?;
                return Ok(ShmRgbaSnapshot {
                    width,
                    height,
                    seq: frame_seq,
                    slot_id,
                    rgba,
                });
            }
        }

        Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "SHM seqlock torn-read retry budget exhausted",
        ))
    }
}

fn pack_to_tight_rgba(
    mut raw: Vec<u8>,
    width: u32,
    height: u32,
    stride: u32,
    format: ShmPixelFormat,
) -> io::Result<Vec<u8>> {
    let row_bytes = (width as usize)
        .checked_mul(4)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "RGBA row_bytes overflow"))?;
    let stride_usize = stride as usize;
    let tight_len = row_bytes
        .checked_mul(height as usize)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "RGBA tight_len overflow"))?;

    if stride_usize == row_bytes {
        if format == ShmPixelFormat::Bgra8 {
            for px in raw.chunks_exact_mut(4) {
                px.swap(0, 2);
            }
        }
        return Ok(raw);
    }

    let mut out = vec![0u8; tight_len];
    for y in 0..(height as usize) {
        let src_row = &raw[y * stride_usize..y * stride_usize + row_bytes];
        let dst_row = &mut out[y * row_bytes..(y + 1) * row_bytes];
        dst_row.copy_from_slice(src_row);
        if format == ShmPixelFormat::Bgra8 {
            for px in dst_row.chunks_exact_mut(4) {
                px.swap(0, 2);
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicBool, Ordering as AtomicOrdering},
        Arc,
    };

    #[test]
    fn write_and_read_rgba_and_bgra_with_stride_padding() {
        let name = generate_shm_name("unit");
        let mut writer = ShmRingWriter::create(&name, DEFAULT_SHM_SLOTS, 64, 64).expect("create");
        let reader = ShmRingReader::open(&name).expect("open");

        // 1. Tight RGBA8 4x2
        let mut rgba = vec![0u8; 4 * 2 * 4];
        for (i, px) in rgba.chunks_exact_mut(4).enumerate() {
            px[0] = (i as u8).wrapping_mul(17);
            px[1] = 0x55;
            px[2] = 0xAA;
            px[3] = 0xFF;
        }
        let (slot0, seq1) = writer
            .write_next_frame(4, 2, 16, ShmPixelFormat::Rgba8, &rgba)
            .expect("write rgba");
        assert_eq!(slot0, 0);
        assert_eq!(seq1, 1);

        let snap = reader.read_slot_rgba(slot0).expect("read rgba");
        assert_eq!(snap.width, 4);
        assert_eq!(snap.height, 2);
        assert_eq!(snap.seq, 1);
        assert_eq!(snap.rgba, rgba);

        // 2. Padded BGRA8 2x2 with stride = 16 (8 bytes padding per row)
        let mut bgra_padded = vec![0x99u8; 16 * 2];
        // Row 0: [B=10, G=20, R=30, A=255], [B=40, G=50, R=60, A=255]
        bgra_padded[0..8].copy_from_slice(&[10, 20, 30, 255, 40, 50, 60, 255]);
        // Row 1: [B=70, G=80, R=90, A=255], [B=100, G=110, R=120, A=255]
        bgra_padded[16..24].copy_from_slice(&[70, 80, 90, 255, 100, 110, 120, 255]);

        let (slot1, seq2) = writer
            .write_next_frame(2, 2, 16, ShmPixelFormat::Bgra8, &bgra_padded)
            .expect("write bgra");
        assert_eq!(slot1, 1);
        assert_eq!(seq2, 2);

        let snap2 = reader.read_slot_rgba(slot1).expect("read bgra");
        assert_eq!(snap2.width, 2);
        assert_eq!(snap2.height, 2);
        assert_eq!(snap2.seq, 2);
        assert_eq!(
            snap2.rgba,
            vec![
                30, 20, 10, 255, 60, 50, 40, 255, 90, 80, 70, 255, 120, 110, 100, 255
            ]
        );
        assert_eq!(reader.latest_seq(), 2);
    }

    #[test]
    fn rejects_invalid_names_and_oversized_dimensions() {
        assert!(ShmRingWriter::create("../evil", 2, 64, 64).is_err());
        assert!(ShmRingWriter::create("not-prefixed", 2, 64, 64).is_err());
        assert!(ShmRingWriter::create(&generate_shm_name("zero"), 2, 0, 64).is_err());
        assert!(ShmRingWriter::create(&generate_shm_name("huge"), 2, MAX_SHM_WIDTH + 1, 64).is_err());
        // 7680x4320x4 exceeds 64 MiB slot cap
        assert!(ShmRingWriter::create(&generate_shm_name("8k"), 2, 7680, 4320).is_err());
        assert!(ShmRingWriter::create(&generate_shm_name("slots"), MAX_SHM_SLOTS + 1, 64, 64).is_err());
        assert!(ShmRingReader::open("../escape").is_err());
    }

    #[test]
    fn seqlock_rejects_active_writer_and_prevents_torn_reads_under_contention() {
        let name = generate_shm_name("seqlock");
        let mut writer = ShmRingWriter::create(&name, 1, 128, 128).expect("create");
        let reader = ShmRingReader::open(&name).expect("open");

        // Unwritten slot returns WouldBlock
        let err = reader.read_slot_rgba(0).expect_err("unwritten slot");
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);

        // Forced odd seqlock returns WouldBlock (never returns torn frame)
        let solid = vec![0x42u8; 128 * 128 * 4];
        writer
            .write_slot(0, 1, 128, 128, 128 * 4, ShmPixelFormat::Rgba8, &solid)
            .unwrap();
        writer.force_odd_seqlock_for_test(0);
        let err_odd = reader.read_slot_rgba(0).expect_err("odd seqlock must block");
        assert_eq!(err_odd.kind(), io::ErrorKind::WouldBlock);

        // Concurrent writer hammering slot 0 with alternating uniform frames; reader must NEVER
        // observe a torn/mixed frame!
        let stop = Arc::new(AtomicBool::new(false));
        let stop_w = Arc::clone(&stop);
        let writer_handle = std::thread::spawn(move || {
            let mut seq = 2u64;
            let mut buf = vec![0u8; 32 * 32 * 4];
            while !stop_w.load(AtomicOrdering::Relaxed) {
                let fill = (seq & 0xFF) as u8;
                buf.fill(fill);
                let _ = writer.write_slot(0, seq, 32, 32, 32 * 4, ShmPixelFormat::Rgba8, &buf);
                seq += 1;
                std::thread::yield_now();
            }
        });

        let mut verified_frames = 0usize;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while verified_frames < 200 && std::time::Instant::now() < deadline {
            if let Ok(snap) = reader.read_slot_rgba(0) {
                let first = snap.rgba[0];
                assert!(
                    snap.rgba.iter().all(|&b| b == first),
                    "torn read detected in seqlock frame seq={}",
                    snap.seq
                );
                verified_frames += 1;
            } else {
                std::thread::yield_now();
            }
        }
        stop.store(true, AtomicOrdering::Relaxed);
        writer_handle.join().expect("writer thread");
        assert!(
            verified_frames >= 10,
            "expected multiple untorn frames, got {verified_frames}"
        );
    }

    #[test]
    fn cleanup_on_drop_releases_shm_resource() {
        let name = generate_shm_name("cleanup");
        {
            let mut writer = ShmRingWriter::create(&name, 2, 32, 32).expect("create");
            let buf = vec![0xFFu8; 32 * 32 * 4];
            writer
                .write_next_frame(32, 32, 32 * 4, ShmPixelFormat::Rgba8, &buf)
                .unwrap();
            let reader = ShmRingReader::open(&name).expect("open while alive");
            assert_eq!(reader.read_slot_rgba(0).unwrap().width, 32);
        }
        // After both writer and reader drop:
        // - Windows kernel destroys the Local\ section so open fails.
        // - Unix unlinks the .shm backing file so open fails and file no longer exists.
        #[cfg(unix)]
        assert!(
            !unix_shm_file_path(&name).exists(),
            "Unix SHM file should be unlinked on Drop"
        );
        assert!(
            ShmRingReader::open(&name).is_err(),
            "SHM mapping should no longer be openable after drop"
        );
    }
}
