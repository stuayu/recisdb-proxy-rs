//! Windows BonDriver wrapper implementation.

#![allow(non_snake_case, non_camel_case_types, dead_code)]

use std::io;
use std::mem::ManuallyDrop;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};

use cpp_utils::{DynamicCast, MutPtr, Ptr};
use log::{debug, error, info};

// Keep this in sync with tuner/shared.rs::MAX_TS_READ_BUFFER_SIZE. This
// FFI-side guard runs before allocating the native chunk's carry-over.
const MAX_TS_NATIVE_CHUNK_SIZE: usize = 256 * 1024 * 1024;

// Include generated bindings
include!(concat!(env!("OUT_DIR"), "/BonDriver_binding.rs"));

// FFI declarations for C++ wrapper functions

mod ib1 {
    use super::{IBonDriver, BOOL, BYTE, DWORD};

    extern "C" {
        pub fn C_OpenTuner(b: *mut IBonDriver) -> BOOL;
        pub fn C_CloseTuner(b: *mut IBonDriver);
        pub fn C_SetChannel(b: *mut IBonDriver, bCh: BYTE) -> BOOL;
        pub fn C_GetSignalLevel(b: *mut IBonDriver) -> f32;

        pub fn C_WaitTsStream(b: *mut IBonDriver, dwTimeOut: DWORD) -> DWORD;

        // ★ 修正：this が必要
        pub fn C_GetReadyCount(b: *mut IBonDriver) -> DWORD;

        // ★ 1つ目：BYTE* dst 版（コピーしてもらう）
        pub fn C_GetTsStream(
            b: *mut IBonDriver,
            pDst: *mut BYTE,
            pdwSize: *mut DWORD,
            pdwRemain: *mut DWORD,
        ) -> BOOL;

        // ★ 追加：BYTE** ppDst 版（ゼロコピーの可能性がある）
        pub fn C_GetTsStream2(
            b: *mut IBonDriver,
            ppDst: *mut *mut BYTE,
            pdwSize: *mut DWORD,
            pdwRemain: *mut DWORD,
        ) -> BOOL;

        pub fn C_PurgeTsStream(b: *mut IBonDriver);
        pub fn C_Release(b: *mut IBonDriver);
        pub fn CreateBonDriver() -> *mut IBonDriver;
    }
}

mod ib2 {
    use super::{IBonDriver2, BOOL, DWORD, LPCTSTR};

    extern "C" {
        pub fn C_EnumTuningSpace(b: *mut IBonDriver2, dwSpace: DWORD) -> LPCTSTR;
        pub fn C_EnumChannelName2(b: *mut IBonDriver2, dwSpace: DWORD, dwChannel: DWORD)
            -> LPCTSTR;
        pub fn C_SetChannel2(b: *mut IBonDriver2, dwSpace: DWORD, dwChannel: DWORD) -> BOOL;
    }
}

mod ib3 {
    use super::{IBonDriver3, BOOL};

    extern "C" {
        pub fn C_SetLnbPower(b: *mut IBonDriver3, bEnable: BOOL) -> BOOL;
    }
}

mod ib_utils {
    use super::{IBonDriver, IBonDriver2, IBonDriver3};

    extern "C" {
        pub fn interface_check_2(i: *mut IBonDriver) -> *mut IBonDriver2;
        pub fn interface_check_3(i: *mut IBonDriver2) -> *mut IBonDriver3;
        pub fn interface_check_2_const(i: *const IBonDriver) -> *const IBonDriver2;
        pub fn interface_check_3_const(i: *const IBonDriver2) -> *const IBonDriver3;
    }

    pub fn from_wide_ptr(ptr: *const u16) -> Option<String> {
        if ptr.is_null() {
            return None;
        }
        const MAX_WIDE_LEN: usize = 32768;
        unsafe {
            let len = (0..MAX_WIDE_LEN as isize).position(|i| *ptr.offset(i) == 0)?;
            if len == 0 {
                return None;
            }
            let slice = std::slice::from_raw_parts(ptr, len);
            String::from_utf16(slice).ok()
        }
    }
}

impl DynamicCast<IBonDriver2> for IBonDriver {
    unsafe fn dynamic_cast(ptr: Ptr<Self>) -> Ptr<IBonDriver2> {
        Ptr::from_raw(ib_utils::interface_check_2_const(ptr.as_raw_ptr()))
    }

    unsafe fn dynamic_cast_mut(ptr: MutPtr<Self>) -> MutPtr<IBonDriver2> {
        MutPtr::from_raw(ib_utils::interface_check_2(ptr.as_mut_raw_ptr()))
    }
}

impl DynamicCast<IBonDriver3> for IBonDriver2 {
    unsafe fn dynamic_cast(ptr: Ptr<Self>) -> Ptr<IBonDriver3> {
        Ptr::from_raw(ib_utils::interface_check_3_const(ptr.as_raw_ptr()))
    }

    unsafe fn dynamic_cast_mut(ptr: MutPtr<Self>) -> MutPtr<IBonDriver3> {
        MutPtr::from_raw(ib_utils::interface_check_3(ptr.as_mut_raw_ptr()))
    }
}

/// Counters for diagnosing large proxy-driver reads and carry-over.
#[derive(Debug, Clone, Copy, Default)]
pub struct GetTsStreamStats {
    pub calls: u64,
    pub bytes: u64,
    pub max_chunk: u64,
    pub pending_peak: u64,
}

/// Internal BonDriver interface wrapper.
struct IBon {
    version: u8,
    ibon1: NonNull<IBonDriver>,
    ibon2: Option<NonNull<IBonDriver2>>,
    ibon3: Option<NonNull<IBonDriver3>>,
    /// TS bytes handed over by `GetTsStream` that did not fit in the caller's
    /// buffer, kept for the next call.
    ///
    /// `GetTsStream` *consumes* the driver's internal buffer: whatever it
    /// reports in `pdwSize` is gone from the driver whether or not we copied it
    /// all.  Truncating to the caller's buffer therefore does not defer the
    /// tail, it destroys it — and the cut lands wherever the buffer happens to
    /// end, mid-TS-packet, so the reader also loses packet alignment.  Proxy
    /// drivers (BonDriver_NetworkProxy, BonDriverProxyEx) hand back far larger
    /// chunks than a hardware driver, which is why this only bites in a
    /// cascaded setup.
    pending: std::sync::Mutex<Vec<u8>>,
    /// Driver-reported remaining-data hint behind the current native chunk.
    /// Preserve the hint while `pending` is drained without another native
    /// call so the reader continues to skip `WaitTsStream`.
    native_remaining_hint: AtomicU64,
    read_calls: AtomicU64,
    read_bytes: AtomicU64,
    max_chunk: AtomicU64,
    pending_peak: AtomicU64,
}

impl Drop for IBon {
    fn drop(&mut self) {
        self.ibon3 = None;
        self.ibon2 = None;
        unsafe {
            ib1::C_Release(self.ibon1.as_ptr());
        }
    }
}

impl IBon {
    fn open_tuner(&self) -> Result<(), io::Error> {
        unsafe {
            if ib1::C_OpenTuner(self.ibon1.as_ptr()) != 0 {
                info!("[BonDriver] OpenTuner succeeded");
                Ok(())
            } else {
                let msg = format!(
                    "OpenTuner failed - tuner may be in use, not present, or hardware error"
                );
                error!("[BonDriver] {}", msg);
                Err(io::Error::new(io::ErrorKind::ConnectionRefused, msg))
            }
        }
    }

    fn close_tuner(&self) {
        unsafe {
            ib1::C_CloseTuner(self.ibon1.as_ptr());
        }
    }

    fn set_channel(&self, ch: u8) -> Result<(), io::Error> {
        unsafe {
            if ib1::C_SetChannel(self.ibon1.as_ptr(), ch) != 0 {
                Ok(())
            } else {
                let msg = format!(
                    "SetChannel failed for channel={} - channel may not exist or tuner not ready",
                    ch
                );
                debug!("[BonDriver] {}", msg);
                Err(io::Error::new(io::ErrorKind::AddrNotAvailable, msg))
            }
        }
    }

    fn set_channel_by_space(&self, space: u32, ch: u32) -> Result<(), io::Error> {
        let iface = self.ibon2.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "IBonDriver2 not supported by this driver",
            )
        })?;
        unsafe {
            if ib2::C_SetChannel2(iface.as_ptr(), space, ch) != 0 {
                Ok(())
            } else {
                let msg = format!("SetChannel2 failed for space={}, channel={} - channel may not exist or tuner not ready", space, ch);
                debug!("[BonDriver] {}", msg);
                Err(io::Error::new(io::ErrorKind::AddrNotAvailable, msg))
            }
        }
    }

    fn get_signal_level(&self) -> f32 {
        unsafe { ib1::C_GetSignalLevel(self.ibon1.as_ptr()) }
    }

    fn wait_ts_stream(&self, timeout_ms: u32) -> bool {
        unsafe { ib1::C_WaitTsStream(self.ibon1.as_ptr(), timeout_ms) != 0 }
    }

    /// GetTsStream using BYTE** version (zero-copy).
    /// Most BonDriver implementations (especially proxy-based ones like BonDriverProxyEx)
    /// only implement this version properly. The BYTE* copy version is often unimplemented.
    pub(crate) fn GetTsStream(&self, buf: &mut [u8]) -> Result<(usize, usize), io::Error> {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        // Anything left over from the previous call goes out first, so the byte
        // order of the stream is preserved.
        if !pending.is_empty() {
            let n = pending.len().min(buf.len());
            buf[..n].copy_from_slice(&pending[..n]);
            pending.drain(..n);
            return Ok((
                n,
                pending
                    .len()
                    .saturating_add(self.native_remaining_hint.load(Ordering::Relaxed) as usize),
            ));
        }

        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut size: u32 = 0;
        let mut remaining: u32 = 0;

        let iface = self.ibon1.as_ptr();
        unsafe {
            let ok = ib1::C_GetTsStream2(
                iface,
                &mut ptr as *mut *mut u8,
                &mut size as *mut u32,
                &mut remaining as *mut u32,
            ) != 0;

            if !ok || ptr.is_null() {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "GetTsStream no data",
                ));
            }

            let size_usize = size as usize;
            if size_usize == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "GetTsStream size=0",
                ));
            }
            if size_usize > MAX_TS_NATIVE_CHUNK_SIZE {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "GetTsStream native chunk {} exceeds safety limit {}",
                        size_usize, MAX_TS_NATIVE_CHUNK_SIZE
                    ),
                ));
            }

            self.read_calls.fetch_add(1, Ordering::Relaxed);
            self.read_bytes
                .fetch_add(size_usize as u64, Ordering::Relaxed);
            self.max_chunk
                .fetch_max(size_usize as u64, Ordering::Relaxed);
            self.native_remaining_hint
                .store(remaining as u64, Ordering::Relaxed);

            // Copy from BonDriver's internal buffer to caller's buffer
            let copy_len = size_usize.min(buf.len());
            std::ptr::copy_nonoverlapping(ptr, buf.as_mut_ptr(), copy_len);

            // The driver considers all `size` bytes delivered, so keep whatever
            // did not fit instead of dropping it mid-packet.
            if size_usize > copy_len {
                let tail = std::slice::from_raw_parts(ptr.add(copy_len), size_usize - copy_len);
                // C_GetTsStream2 has already consumed the complete driver
                // buffer. Never discard the old pending bytes: doing so loses
                // an arbitrary byte offset and permanently breaks TS sync.
                // The caller drains pending before the next native read, so
                // its size is bounded by the driver's returned chunk plus one
                // reader buffer in normal operation.
                pending.extend_from_slice(tail);
                self.pending_peak
                    .fetch_max(pending.len() as u64, Ordering::Relaxed);
            }

            Ok((copy_len, pending.len().saturating_add(remaining as usize)))
        }
    }

    fn purge_ts_stream(&self) {
        // Drop the carry-over too, otherwise the first read after a channel
        // change replays bytes from the previous channel.
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        self.native_remaining_hint.store(0, Ordering::Relaxed);
        unsafe {
            ib1::C_PurgeTsStream(self.ibon1.as_ptr());
        }
    }

    fn enum_tuning_space(&self, space: u32) -> Option<String> {
        let iface = self.ibon2?;
        unsafe {
            let ptr = ib2::C_EnumTuningSpace(iface.as_ptr(), space);
            ib_utils::from_wide_ptr(ptr)
        }
    }

    fn enum_channel_name(&self, space: u32, ch: u32) -> Option<String> {
        let iface = self.ibon2?;
        unsafe {
            let ptr = ib2::C_EnumChannelName2(iface.as_ptr(), space, ch);
            ib_utils::from_wide_ptr(ptr)
        }
    }

    fn read_stats(&self) -> GetTsStreamStats {
        GetTsStreamStats {
            calls: self.read_calls.load(Ordering::Relaxed),
            bytes: self.read_bytes.load(Ordering::Relaxed),
            max_chunk: self.max_chunk.load(Ordering::Relaxed),
            pending_peak: self.pending_peak.load(Ordering::Relaxed),
        }
    }
}

/// High-level BonDriver tuner wrapper.
pub struct BonDriverTuner {
    _dll: ManuallyDrop<BonDriver>,
    ibon: ManuallyDrop<IBon>,
}

impl Drop for BonDriverTuner {
    fn drop(&mut self) {
        let started = std::time::Instant::now();
        unsafe {
            self.ibon.close_tuner();
            let close_ms = started.elapsed().as_millis();
            ManuallyDrop::drop(&mut self.ibon);
            let release_ms = started.elapsed().as_millis() - close_ms;
            ManuallyDrop::drop(&mut self._dll);
            let total_ms = started.elapsed().as_millis();
            if total_ms >= 500 {
                log::warn!(
                    "[BonDriver] Slow unload: CloseTuner={}ms Release={}ms FreeLibrary={}ms",
                    close_ms,
                    release_ms,
                    total_ms - close_ms - release_ms
                );
            }
        }
    }
}

impl BonDriverTuner {
    /// Create a new BonDriver tuner from a DLL path.
    pub fn new(path: &str) -> Result<Self, io::Error> {
        // Verify the path exists first
        let path_str = path.to_string();
        if !std::path::Path::new(path).exists() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("BonDriver file not found: {}", path),
            ));
        }

        let path_canonical = std::fs::canonicalize(path).map_err(|e| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("Cannot access BonDriver path {}: {}", path, e),
            )
        })?;

        info!("[BonDriver] Loading {:?}...", path_canonical);

        let dll = unsafe {
            BonDriver::new(&path_canonical).map_err(|e| {
                let msg = format!("Failed to load BonDriver DLL {}: {}", path, e);
                error!("[BonDriver] {}", msg);
                io::Error::new(io::ErrorKind::NotFound, msg)
            })?
        };

        let ibon = {
            let ptr = unsafe { dll.CreateBonDriver() };
            let ibon1 = NonNull::new(ptr).ok_or_else(|| {
                let msg = format!("BonDriver.CreateBonDriver() returned null for {}", path);
                error!("[BonDriver] {}", msg);
                io::Error::new(io::ErrorKind::Other, msg)
            })?;

            let (ibon2, ibon3) = unsafe {
                let ptr: MutPtr<IBonDriver> = MutPtr::from_raw(ibon1.as_ptr());
                let ibon2 = ptr.dynamic_cast_mut();
                let ibon3 = ibon2.dynamic_cast_mut();
                (
                    NonNull::new(ibon2.as_mut_raw_ptr()),
                    NonNull::new(ibon3.as_mut_raw_ptr()),
                )
            };

            let version = match (ibon2, ibon3) {
                (None, None) => 1,
                (Some(_), None) => 2,
                (Some(_), Some(_)) => 3,
                _ => 0,
            };

            info!("[BonDriver] Interface version: {} for {}", version, path);

            IBon {
                version,
                ibon1,
                ibon2,
                ibon3,
                pending: std::sync::Mutex::new(Vec::new()),
                native_remaining_hint: AtomicU64::new(0),
                read_calls: AtomicU64::new(0),
                read_bytes: AtomicU64::new(0),
                max_chunk: AtomicU64::new(0),
                pending_peak: AtomicU64::new(0),
            }
        };

        // Open tuner
        ibon.open_tuner()?;
        info!("[BonDriver] Tuner opened successfully");

        Ok(Self {
            _dll: ManuallyDrop::new(dll),
            ibon: ManuallyDrop::new(ibon),
        })
    }

    /// Set the channel by space and channel number.
    pub fn set_channel(&self, space: u32, channel: u32) -> Result<(), io::Error> {
        debug!(
            "[BonDriver] SetChannel: space={}, channel={}",
            space, channel
        );
        self.ibon.set_channel_by_space(space, channel)
    }

    /// Get the current signal level.
    pub fn get_signal_level(&self) -> f32 {
        self.ibon.get_signal_level()
    }

    /// A BonDriver DLL exposes no lock flag, so lock state is unknown here.
    pub fn last_channel_locked(&self) -> Option<bool> {
        None
    }

    /// BonDriver DLL は「測れない」と「信号なし」を区別して返せない
    /// (どちらも GetSignalLevel が 0)。区別できるのは px4daemon バックエンドだけ。
    pub fn signal_measurement_unsupported(&self) -> bool {
        false
    }

    /// Wait for TS stream data to become available.
    /// Returns true if data is available, false on timeout.
    pub fn wait_ts_stream(&self, timeout_ms: u32) -> bool {
        self.ibon.wait_ts_stream(timeout_ms)
    }

    /// Get TS stream data.
    pub fn get_ts_stream(&self, buf: &mut [u8]) -> Result<(usize, usize), io::Error> {
        let ibon: &IBon = &*self.ibon;
        ibon.GetTsStream(buf)
    }

    /// Read-side counters for runtime diagnostics.
    pub fn get_ts_stream_stats(&self) -> Option<(u64, u64, u64, u64)> {
        let stats = self.ibon.read_stats();
        Some((
            stats.calls,
            stats.bytes,
            stats.max_chunk,
            stats.pending_peak,
        ))
    }

    /// Purge the TS stream buffer.
    pub fn purge_ts_stream(&self) {
        self.ibon.purge_ts_stream()
    }

    /// Enumerate tuning space name.
    pub fn enum_tuning_space(&self, space: u32) -> Option<String> {
        self.ibon.enum_tuning_space(space)
    }

    /// Enumerate channel name.
    pub fn enum_channel_name(&self, space: u32, channel: u32) -> Option<String> {
        self.ibon.enum_channel_name(space, channel)
    }

    /// Get the BonDriver version.
    pub fn version(&self) -> u8 {
        self.ibon.version
    }
}
