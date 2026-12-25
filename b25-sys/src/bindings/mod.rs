use log::{debug, error, warn};
use pin_project_lite::pin_project;
use std::io::{Error, ErrorKind, Read, Write};
use std::ptr::null_mut;
use std::ptr::NonNull;

use crate::bindings::arib_std_b25::{ARIB_STD_B25, ARIB_STD_B25_BUFFER, B_CAS_CARD};
use crate::bindings::error::AribB25DecoderError;

mod arib_std_b25;
mod error;

#[cfg(feature = "block00cbc")]
mod ffi;

extern "C" {
    #[cfg(feature = "prioritized_card_reader")]
    pub(crate) fn override_card_reader_name_pattern(
        name: *const ::std::os::raw::c_char,
    ) -> ::std::os::raw::c_int;
}

pin_project! {
    pub(crate) struct InnerDecoder {
        #[pin]
        pub dec: NonNull<ARIB_STD_B25>,
        // Card state owned by Rust (working-key path); released by its Drop.
        #[pin]
        cas: Option<Box<B_CAS_CARD>>,
        // Card state allocated by libaribb25 (`create_b_cas_card`). C owns the
        // memory, so it is released through its own function and never boxed.
        native_cas: Option<NonNull<B_CAS_CARD>>,
        // Buffer for excess decoded data that could not fit in the caller's
        // buf during a previous read() call.
        // The C-side get() returns all accumulated decoder output at once and
        // immediately resets its internal work buffer, so if the output exceeds
        // the caller's buffer capacity, we must save the remainder here for
        // subsequent read() calls to avoid data loss.
        pending_data: Vec<u8>,
        pending_offset: usize,
    }
    impl PinnedDrop for InnerDecoder {
        fn drop(this: Pin<&mut Self>) {
            // Order matters: the decoder keeps a pointer to the card, so it
            // goes first. `release` frees the whole C instance (including the
            // work buffers, which grow to megabytes); `dec` dangles afterwards.
            let this = this.get_mut();
            unsafe { this.dec.as_mut().release() };
            drop(this.cas.take());
            if let Some(cas) = this.native_cas.take() {
                unsafe { release_native_card(cas.as_ptr()) };
            }

            debug!("InnerDecoder has been released.")
        }
    }
}

/// Disconnects the card and frees a `create_b_cas_card` instance.
unsafe fn release_native_card(cas: *mut B_CAS_CARD) {
    if let Some(release) = (*cas).release {
        release(cas.cast());
    }
}

/// Frees a decoder that never became an `InnerDecoder`.
struct PendingDecoder(NonNull<ARIB_STD_B25>);

impl PendingDecoder {
    fn into_inner(self) -> NonNull<ARIB_STD_B25> {
        std::mem::ManuallyDrop::new(self).0
    }
}

impl Drop for PendingDecoder {
    fn drop(&mut self) {
        unsafe { self.0.as_mut().release() };
    }
}

impl InnerDecoder {
    #[allow(unused_variables)]
    pub(crate) unsafe fn new(key: bool) -> Result<Self, Error> {
        let dec = NonNull::new(arib_std_b25::create_arib_std_b25())
            .map(PendingDecoder)
            .ok_or_else(|| Error::new(ErrorKind::OutOfMemory, "create_arib_std_b25 failed"))?;

        #[cfg(feature = "block00cbc")]
        if key {
            return Self::new_with_key(dec);
        }
        Self::new_without_key(dec)
    }

    #[cfg(feature = "block00cbc")]
    unsafe fn new_with_key(dec: PendingDecoder) -> Result<Self, Error> {
        let mut cas = B_CAS_CARD::default();
        //Allocate private data inside B_CAS_CARD
        cas.initialize()?;
        let ret = Self {
            dec: dec.into_inner(),
            cas: Some(Box::new(cas)),
            native_cas: None,
            pending_data: Vec::new(),
            pending_offset: 0,
        };
        ret.dec.as_ref().set_b_cas_card(ret.cas.as_ref().unwrap());
        Ok(ret)
    }
    unsafe fn new_without_key(dec: PendingDecoder) -> Result<Self, Error> {
        let Some(cas) = NonNull::new(arib_std_b25::create_b_cas_card()) else {
            return Err(Error::new(
                ErrorKind::Other,
                AribB25DecoderError::ARIB_STD_B25_ERROR_EMPTY_B_CAS_CARD,
            ));
        };
        // Initialize the CAS card
        if let Err(e) = (*cas.as_ptr()).initialize() {
            release_native_card(cas.as_ptr());
            return Err(e);
        }
        dec.0.as_ref().set_b_cas_card(&*cas.as_ptr());
        Ok(Self {
            dec: dec.into_inner(),
            cas: None,
            native_cas: Some(cas),
            pending_data: Vec::new(),
            pending_offset: 0,
        })
    }
}

impl Write for InnerDecoder {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let code = unsafe {
            let buffer_struct = ARIB_STD_B25_BUFFER {
                data: std::mem::transmute::<*const u8, *mut u8>(buf.as_ptr()),
                size: buf.len() as u32,
            };
            self.dec.as_ref().put(&buffer_struct)
        };

        match code {
            0 => Ok(buf.len()),
            _ => {
                let err = AribB25DecoderError::from(code);
                // if greater than 0, it means that the decoder emitted some warnings.
                // if less than 0, it means that the decoder emitted some errors.
                if code > 0 {
                    // suppress warning (The NOT_COMPLETE error is generated at the time of initial reception because of the specification)
                    // warn!("{}", err);
                    Ok(buf.len())
                } else {
                    error!("{}", err);
                    Err(std::io::Error::new(std::io::ErrorKind::Other, err))
                }
            }
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let code = unsafe { self.dec.as_ref().flush() };

        match code {
            0 => Ok(()),
            _ => {
                let err = AribB25DecoderError::from(code);
                // if greater than 0, it means that the decoder emitted some warnings.
                // if less than 0, it means that the decoder emitted some errors.
                if code > 0 {
                    warn!("{}", err);
                    Ok(())
                } else {
                    error!("{}", err);
                    Err(std::io::Error::new(std::io::ErrorKind::Other, err))
                }
            }
        }
    }
}

impl Read for InnerDecoder {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        // Per Read contract, zero-length buffer reads must return immediately.
        if buf.is_empty() {
            return Ok(0);
        }

        // First, drain any previously buffered excess data from a prior
        // decoder get() call that returned more bytes than the caller's
        // buffer could accept.
        // While pending_data still has data, we must not call the C-side
        // decoder again, because get() would return an empty or unrelated
        // buffer (its internal state was already consumed on the previous call).
        if self.pending_offset < self.pending_data.len() {
            let available = self.pending_data.len() - self.pending_offset;
            let copy_size = std::cmp::min(available, buf.len());
            let start = self.pending_offset;
            let end = start + copy_size;
            buf[..copy_size].copy_from_slice(&self.pending_data[start..end]);
            self.pending_offset += copy_size;
            if self.pending_offset >= self.pending_data.len() {
                self.pending_data.clear();
                self.pending_offset = 0;
            }
            return Ok(copy_size);
        }

        // pending_data is empty; fetch new decoded data from the C-side decoder.
        let (code, sz) = unsafe {
            let mut buffer_struct = ARIB_STD_B25_BUFFER {
                data: null_mut(),
                size: 0,
            };

            let code = self.dec.as_ref().get(&mut buffer_struct);
            if buffer_struct.data.is_null() {
                (0, 0)
            } else {
                let decoder_output_size = buffer_struct.size as usize;
                let copy_size = std::cmp::min(decoder_output_size, buf.len());
                std::ptr::copy_nonoverlapping(
                    buffer_struct.data as *const u8,
                    buf.as_mut_ptr(),
                    copy_size,
                );
                // If the decoder returned more data than buf can hold,
                // save the remainder in pending_data for subsequent read() calls.
                // The C-side get() has already reset its internal work buffer, so
                // the returned pointer is valid until the next put() call; we must
                // copy the excess now to avoid data loss.
                if decoder_output_size > buf.len() {
                    let excess_start = buf.len();
                    let excess = std::slice::from_raw_parts(
                        (buffer_struct.data as *const u8).add(excess_start),
                        decoder_output_size - excess_start,
                    );
                    let required_size = decoder_output_size - excess_start;
                    self.pending_data.clear();
                    if self.pending_data.capacity() < required_size {
                        self.pending_data
                            .reserve(required_size - self.pending_data.capacity());
                    }
                    self.pending_data.extend_from_slice(excess);
                    self.pending_offset = 0;
                }
                (code, copy_size)
            }
        };

        match code {
            0 => Ok(sz),
            _ => {
                let err = AribB25DecoderError::from(code);
                // if greater than 0, it means that the decoder emitted some warnings.
                // if less than 0, it means that the decoder emitted some errors.
                if code > 0 {
                    warn!("{}", err);
                    Ok(sz)
                } else {
                    error!("{}", err);
                    Err(std::io::Error::new(std::io::ErrorKind::Other, err))
                }
            }
        }
    }
}
