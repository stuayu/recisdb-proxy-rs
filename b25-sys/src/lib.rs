use log::info;
use std::cell::Cell;
use std::io::{Error, Read, Write};
use std::sync::OnceLock;
use std::sync::{Mutex, MutexGuard};

use crate::bindings::InnerDecoder;

#[cfg(feature = "block00cbc")]
mod access_control;
mod bindings;
mod boncaslink;
#[cfg(unix)]
mod pcsc_shim;
#[cfg(windows)]
mod pcsc_windows;
#[cfg(target_os = "macos")]
mod px4_card;

static KEY0: Mutex<Vec<u64>> = Mutex::new(Vec::new());
static KEY1: Mutex<Vec<u64>> = Mutex::new(Vec::new());
static DECODER_CREATION: OnceLock<Mutex<()>> = OnceLock::new();
#[cfg(feature = "prioritized_card_reader")]
static DEFAULT_CARD_READER: OnceLock<Mutex<Option<String>>> = OnceLock::new();

fn decoder_creation_lock() -> MutexGuard<'static, ()> {
    DECODER_CREATION
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Hand a reader-name pattern to libaribb25.
///
/// The C side takes `const TCHAR *`. libaribb25 is built with `UNICODE` on
/// Windows, so there `TCHAR` is `wchar_t` and the name must be UTF-16. Passing
/// an 8-bit string makes C read past its end: an empty name turns into
/// trailing heap bytes, no reader matches that garbage, and every decoder fails
/// with `ALL_READERS_CONNECTION_FAILED`.
///
/// Returns `false` for an interior NUL or a name libaribb25 rejects.
#[cfg(feature = "prioritized_card_reader")]
fn override_reader_pattern(name: &str) -> bool {
    if name.contains('\0') {
        return false;
    }
    #[cfg(windows)]
    let encoded: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    #[cfg(not(windows))]
    let encoded: Vec<u8> = name.bytes().chain(std::iter::once(0)).collect();
    unsafe { crate::bindings::override_card_reader_name_pattern(encoded.as_ptr().cast()) == 0 }
}

/// Set keys so that ECM/EMM could be interpreted by StreamDecoder.
pub fn set_keys(key0: Vec<u64>, key1: Vec<u64>) {
    KEY0.lock().unwrap().clear();
    KEY0.lock().unwrap().extend(key0);
    KEY1.lock().unwrap().clear();
    KEY1.lock().unwrap().extend(key1);
}

/// Tell libaribb25 which card reader to use, by exact name.
///
/// Without this, libaribb25 walks every reader the PC/SC daemon reports and
/// tries to talk to each one in turn. On a machine with a non-B-CAS reader
/// attached (a bank-card/EMV reader, say) that costs several seconds per
/// decoder start, and the first reader to answer wins even if it is the wrong
/// one. Pass a name from [`list_card_readers`] to skip straight to it.
///
/// The name must match what PC/SC reports exactly; `false` means libaribb25
/// rejected it (1024 characters or longer). An empty name restores automatic
/// probing across all readers.
///
/// Takes `&str` but hands C a NUL-terminated copy — the C side runs `strlen`
/// on it, and a bare `str::as_ptr()` is not NUL-terminated. An interior NUL
/// makes this return `false` rather than silently truncating.
#[cfg(feature = "prioritized_card_reader")]
pub fn set_card_reader_name(name: &str) -> bool {
    let _guard = decoder_creation_lock();
    if !override_reader_pattern(name) {
        return false;
    }
    let value = name.to_owned();
    *DEFAULT_CARD_READER
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = if value.is_empty() { None } else { Some(value) };
    true
}

#[cfg(not(feature = "prioritized_card_reader"))]
pub fn set_card_reader_name(_name: &str) -> bool {
    false
}

pub use crate::pcsc_readers::list_card_readers;
mod pcsc_readers;

/// Name exposed for the BonCasLink virtual card reader.
pub const BONCASLINK_READER_NAME: &str = boncaslink::BONCASLINK_READER_NAME;

/// Configure the BonCasLink smart-card server used by the virtual PC/SC reader.
/// An empty address or `None` disables the virtual reader; an omitted port uses 6900.
pub fn set_boncaslink_server(addr: Option<&str>) -> Result<(), String> {
    boncaslink::set_server(addr)
}

/// Validate and normalize a BonCasLink server address.
pub fn normalize_boncaslink_address(addr: &str) -> Result<String, String> {
    boncaslink::normalize_address(addr)
}

/// Drop registered BonCasLink readers whose names are not in `names`.
pub fn retain_boncaslink_readers(names: &[String]) {
    boncaslink::retain_registered_readers(names);
}

/// Register an address-specific virtual reader and return its PC/SC reader name.
pub fn register_boncaslink_reader(addr: &str) -> Result<String, String> {
    boncaslink::register_reader(addr)
}

/// Decode ARIB-STD-B25 stream with libaribb25. Both `Read` and `Write` are implemented.
pub struct StreamDecoder {
    received: Cell<usize>,
    sent: Cell<usize>,
    inner: Mutex<InnerDecoder>,
}
impl Drop for StreamDecoder {
    fn drop(&mut self) {
        info!(
            "Decoder: {}B received, and {}B converted.",
            self.received.get(),
            self.sent.get()
        );
    }
}

pub struct DecoderOptions {
    pub enable_working_key: bool,
    pub round: i32,
    pub strip: bool,
    pub emm: bool,
    pub simd: bool,
}

impl Default for DecoderOptions {
    fn default() -> Self {
        Self {
            enable_working_key: false,
            round: 4,
            strip: true,
            emm: false,
            simd: true,
        }
    }
}

impl StreamDecoder {
    pub fn new(opt: DecoderOptions) -> Result<Self, Error> {
        Self::with_card_reader(opt, None)
    }

    /// Construct a decoder using a reader name only for this decoder instance.
    /// libaribb25 connects during `InnerDecoder::new`, while the temporary
    /// process-global pattern is protected by `DECODER_CREATION`.
    pub fn with_card_reader(opt: DecoderOptions, reader: Option<&str>) -> Result<Self, Error> {
        let _guard = decoder_creation_lock();
        #[cfg(feature = "prioritized_card_reader")]
        let default = DEFAULT_CARD_READER
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        #[cfg(feature = "prioritized_card_reader")]
        {
            let selected = reader.or(default.as_deref()).unwrap_or("");
            if !override_reader_pattern(selected) {
                return Err(Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "invalid card reader name",
                ));
            }
        }
        #[cfg(not(feature = "prioritized_card_reader"))]
        if reader.is_some() {
            return Err(Error::new(
                std::io::ErrorKind::Unsupported,
                "b25-sys built without prioritized_card_reader feature",
            ));
        }
        let inner_result = unsafe {
            InnerDecoder::new(opt.enable_working_key).map(|inner| {
                // Set options to the decoder
                inner.dec.as_ref().set_multi2_round(opt.round);
                inner.dec.as_ref().set_strip(if opt.strip { 1 } else { 0 });
                inner.dec.as_ref().set_emm_proc(if opt.emm { 1 } else { 0 });
                inner
                    .dec
                    .as_ref()
                    .set_simd_mode(if opt.simd { 3 } else { 0 });
                inner
            })
        };

        // Restore the process default immediately after construction. The
        // decoder retains its connected card; libaribb25 has no later reconnect
        // path (the only other connect_card calls are disabled legacy code).
        #[cfg(feature = "prioritized_card_reader")]
        {
            let _ = override_reader_pattern(default.as_deref().unwrap_or(""));
        }
        let inner = inner_result?;

        Ok(Self {
            received: Cell::new(0),
            sent: Cell::new(0),
            inner: Mutex::new(inner),
        })
    }
}

#[cfg(test)]
mod decoder_creation_tests {
    use super::decoder_creation_lock;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn decoder_creation_lock_serializes_pattern_scopes_without_a_card() {
        let guard = decoder_creation_lock();
        let (started_tx, started_rx) = mpsc::channel();
        let (acquired_tx, acquired_rx) = mpsc::channel();
        let other = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let _guard = decoder_creation_lock();
            acquired_tx.send(()).unwrap();
        });
        started_rx.recv().unwrap();
        assert!(acquired_rx.recv_timeout(Duration::from_millis(20)).is_err());
        drop(guard);
        acquired_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        other.join().unwrap();
    }
}

#[cfg(all(test, any(target_arch = "x86", target_arch = "x86_64")))]
mod multi2_simd_tests {
    use std::ffi::c_void;

    const INSTRUCTION_NORMAL: i32 = 0;
    const INSTRUCTION_SSSE3: i32 = 2;
    const INSTRUCTION_AVX2: i32 = 3;

    #[cfg(all(target_os = "windows", target_env = "msvc"))]
    type DecryptSize = isize;
    #[cfg(not(all(target_os = "windows", target_env = "msvc")))]
    type DecryptSize = i32;

    #[repr(C)]
    struct Multi2Api {
        private_data: *mut c_void,
        release: Option<unsafe extern "C" fn(*mut c_void)>,
        add_ref: Option<unsafe extern "C" fn(*mut c_void) -> i32>,
        set_round: Option<unsafe extern "C" fn(*mut c_void, i32) -> i32>,
        set_simd: Option<unsafe extern "C" fn(*mut c_void, i32) -> i32>,
        set_system_key: Option<unsafe extern "C" fn(*mut c_void, *mut u8) -> i32>,
        set_init_cbc: Option<unsafe extern "C" fn(*mut c_void, *mut u8) -> i32>,
        set_scramble_key: Option<unsafe extern "C" fn(*mut c_void, *mut u8) -> i32>,
        clear_scramble_key: Option<unsafe extern "C" fn(*mut c_void) -> i32>,
        encrypt: Option<unsafe extern "C" fn(*mut c_void, i32, *mut u8, i32) -> i32>,
        decrypt: Option<unsafe extern "C" fn(*mut c_void, i32, *mut u8, DecryptSize) -> i32>,
    }

    unsafe extern "C" {
        fn create_multi2() -> *mut Multi2Api;
        fn get_supported_simd_instruction() -> i32;
    }

    struct Cipher(*mut Multi2Api);

    impl Cipher {
        fn new(
            system: &mut [u8; 32],
            cbc: &mut [u8; 8],
            scramble: &mut [u8; 16],
            instruction: i32,
        ) -> Self {
            unsafe {
                let api = create_multi2();
                assert!(!api.is_null());
                let mut cipher = Self(api);
                cipher.set_round(4);
                cipher.set_simd(instruction);
                assert_eq!(
                    ((*api).set_system_key.unwrap())(api.cast(), system.as_mut_ptr()),
                    0
                );
                assert_eq!(
                    ((*api).set_init_cbc.unwrap())(api.cast(), cbc.as_mut_ptr()),
                    0
                );
                cipher.set_scramble_key(scramble);
                cipher
            }
        }

        fn uses_simd(&self, scalar: &Self) -> bool {
            unsafe {
                !std::ptr::fn_addr_eq((*self.0).decrypt.unwrap(), (*scalar.0).decrypt.unwrap())
            }
        }

        fn set_scramble_key(&mut self, scramble: &mut [u8; 16]) {
            unsafe {
                let set_key = (*self.0).set_scramble_key.unwrap();
                assert_eq!(set_key(self.0.cast(), scramble.as_mut_ptr()), 0);
            }
        }

        fn set_simd(&mut self, instruction: i32) {
            unsafe {
                let api = &mut *self.0;
                let result = (api.set_simd.unwrap())(self.0.cast(), instruction);
                // The scalar selector returns a legacy error when SIMD is
                // compiled in; it still installs the scalar decrypt path.
                if instruction != INSTRUCTION_NORMAL {
                    assert_eq!(result, 0);
                }
            }
        }

        fn set_round(&mut self, round: i32) {
            unsafe {
                let api = &mut *self.0;
                assert_eq!((api.set_round.unwrap())(self.0.cast(), round), 0);
            }
        }

        fn encrypt(&mut self, type_: i32, bytes: &mut [u8]) {
            unsafe {
                let api = &mut *self.0;
                assert_eq!(
                    (api.encrypt.unwrap())(
                        self.0.cast(),
                        type_,
                        bytes.as_mut_ptr(),
                        bytes.len() as i32
                    ),
                    0
                );
            }
        }

        fn decrypt(&mut self, type_: i32, bytes: &mut [u8]) {
            unsafe {
                let api = &mut *self.0;
                assert_eq!(
                    (api.decrypt.unwrap())(
                        self.0.cast(),
                        type_,
                        bytes.as_mut_ptr(),
                        bytes.len() as DecryptSize
                    ),
                    0
                );
            }
        }
    }

    impl Drop for Cipher {
        fn drop(&mut self) {
            unsafe {
                let api = &mut *self.0;
                (api.release.unwrap())(self.0.cast());
            }
        }
    }

    #[test]
    fn simd_matches_scalar_for_all_short_lengths_keys_and_scramble_types() {
        let keys = [0x11u8, 0x53, 0xa7].map(|seed| {
            let system = std::array::from_fn(|i| seed.wrapping_add((i * 7) as u8));
            let cbc = std::array::from_fn(|i| seed.wrapping_mul(3).wrapping_add(i as u8));
            let scramble = std::array::from_fn(|i| seed.wrapping_add((i * 13) as u8));
            (system, cbc, scramble)
        });

        let mut vectors = Vec::new();
        for (key_index, (system, cbc, scramble)) in keys.iter().enumerate() {
            for type_ in [0x01i32, 0x02] {
                for len in 1..=184 {
                    let mut plaintext: Vec<u8> = (0..len)
                        .map(|i| {
                            (i as u8)
                                .wrapping_mul(37)
                                .wrapping_add((key_index * 19 + type_ as usize) as u8)
                        })
                        .collect();
                    let mut cipher = Cipher::new(
                        &mut system.clone(),
                        &mut cbc.clone(),
                        &mut scramble.clone(),
                        INSTRUCTION_NORMAL,
                    );
                    cipher.encrypt(type_, &mut plaintext);
                    let ciphertext = plaintext.clone();
                    cipher.decrypt(type_, &mut plaintext);
                    vectors.push((*system, *cbc, *scramble, type_, ciphertext, plaintext));
                }
            }
        }

        let requested = INSTRUCTION_AVX2;
        let supported = unsafe { get_supported_simd_instruction() };
        if supported < INSTRUCTION_SSSE3 {
            eprintln!(
                "MULTI2 SIMD test skipped: CPU supports instruction level {supported}, below SSSE3"
            );
            return;
        }

        let (mut system, mut cbc, mut scramble) = ([0; 32], [0; 8], [0; 16]);
        let scalar = Cipher::new(&mut system, &mut cbc, &mut scramble, INSTRUCTION_NORMAL);
        let simd = Cipher::new(&mut system, &mut cbc, &mut scramble, requested);
        assert!(simd.uses_simd(&scalar));

        for (system, cbc, scramble, type_, ciphertext, expected) in vectors {
            let (mut system, mut cbc, mut scramble) = (system, cbc, scramble);
            // Exercise unaligned input and keep sentinels around the exact
            // caller-owned range, including the 184-byte fast path.
            for offset in 1..=7 {
                let mut guarded = vec![0xA5; offset + ciphertext.len() + 8];
                guarded[offset..offset + ciphertext.len()].copy_from_slice(&ciphertext);
                let mut cipher = Cipher::new(&mut system, &mut cbc, &mut scramble, requested);
                cipher.decrypt(type_, &mut guarded[offset..offset + ciphertext.len()]);
                assert!(guarded[..offset].iter().all(|&b| b == 0xA5));
                assert!(guarded[offset + ciphertext.len()..]
                    .iter()
                    .all(|&b| b == 0xA5));
                assert_eq!(
                    &guarded[offset..offset + ciphertext.len()],
                    expected,
                    "SIMD mismatch for type {type_}, len {}, offset {offset}",
                    ciphertext.len()
                );
            }
        }
    }

    #[test]
    fn parallel_multi2_instances_keep_their_own_simd_keys() {
        use std::{sync::Barrier, thread};

        let supported = unsafe { get_supported_simd_instruction() };
        if supported < INSTRUCTION_SSSE3 {
            eprintln!(
                "MULTI2 SIMD test skipped: CPU supports instruction level {supported}, below SSSE3"
            );
            return;
        }

        const WORKERS: usize = 8;
        let start = Barrier::new(WORKERS);
        thread::scope(|scope| {
            for worker in 0..WORKERS {
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    let instruction = if worker % 2 == 0 {
                        INSTRUCTION_AVX2
                    } else {
                        INSTRUCTION_SSSE3
                    };
                    for iteration in 0..64 {
                        let mut system = [3 + worker as u8; 32];
                        let mut cbc = [7 + iteration as u8; 8];
                        let mut scramble =
                            std::array::from_fn(|i| (worker * 11 + iteration * 7 + i) as u8);
                        let mut simd =
                            Cipher::new(&mut system, &mut cbc, &mut scramble, instruction);
                        let mut scalar =
                            Cipher::new(&mut system, &mut cbc, &mut scramble, INSTRUCTION_NORMAL);
                        assert!(simd.uses_simd(&scalar));

                        // Rekey while a scalar decoder is alive. On an AVX2
                        // build other workers also select a different format.
                        scramble[0] ^= 1;
                        scalar.set_scramble_key(&mut scramble);
                        simd.set_scramble_key(&mut scramble);
                        let plaintext: [u8; 184] =
                            std::array::from_fn(|i| (i * 17 + iteration) as u8);
                        let mut ciphertext = plaintext;
                        scalar.encrypt(0x01, &mut ciphertext);
                        let mut result = ciphertext;
                        simd.decrypt(0x01, &mut result);
                        assert_eq!(result, plaintext);

                        // Selecting SIMD after a key was set must also pack
                        // that key for the newly selected decrypt function.
                        simd.set_simd(INSTRUCTION_NORMAL);
                        for byte in &mut scramble {
                            *byte ^= 0xAA;
                        }
                        scalar.set_scramble_key(&mut scramble);
                        simd.set_scramble_key(&mut scramble);
                        simd.set_simd(instruction);
                        assert!(simd.uses_simd(&scalar));
                        let mut ciphertext = plaintext;
                        scalar.encrypt(0x01, &mut ciphertext);
                        simd.decrypt(0x01, &mut ciphertext);
                        assert_eq!(ciphertext, plaintext);
                    }
                });
            }
        });
    }

    #[test]
    fn non_four_rounds_keep_scalar_behavior_after_simd_selection() {
        let (mut system, mut cbc, mut scramble) = ([0x31; 32], [0x72; 8], [0x19; 16]);
        let mut source: Vec<u8> = (0..184).map(|i| (i * 29) as u8).collect();
        let mut scalar = Cipher::new(&mut system, &mut cbc, &mut scramble, INSTRUCTION_NORMAL);
        scalar.set_round(6);
        scalar.encrypt(0x01, &mut source);
        let ciphertext = source.clone();
        scalar.decrypt(0x01, &mut source);
        let expected = source;

        let mut actual = ciphertext;
        let mut cipher = Cipher::new(&mut system, &mut cbc, &mut scramble, INSTRUCTION_AVX2);
        cipher.set_round(6);
        cipher.decrypt(0x01, &mut actual);
        assert_eq!(actual, expected);
    }
}

impl Read for StreamDecoder {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.inner.lock().unwrap().read(buf).map(|value| {
            self.sent.set(self.sent.get() + value);
            value
        })
    }
}

impl Write for StreamDecoder {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.inner.lock().unwrap().write(buf).map(|value| {
            self.received.set(self.received.get() + value);
            value
        })
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.lock().unwrap().flush()
    }
}

#[cfg(all(test, feature = "prioritized_card_reader"))]
mod card_reader_name_tests {
    use super::{set_card_reader_name, DEFAULT_CARD_READER};
    use std::sync::Mutex;

    fn current_default() -> Option<String> {
        DEFAULT_CARD_READER
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Clearing the selection with an empty name must drop the process default,
    /// so that the next decoder probes every reader again.
    #[test]
    fn empty_name_clears_the_default_reader() {
        assert!(set_card_reader_name("b25-sys-test-reader"));
        assert_eq!(current_default().as_deref(), Some("b25-sys-test-reader"));

        assert!(set_card_reader_name(""));
        assert_eq!(current_default(), None);
    }
}
