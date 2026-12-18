use crate::decode_error::DecodeError;
use crate::sys::{
    BrotliDecoderAttachDictionary, BrotliDecoderCreateInstance, BrotliDecoderDecompressStream,
    BrotliDecoderDestroyInstance, BrotliDecoderResult_BROTLI_DECODER_RESULT_ERROR,
    BrotliDecoderResult_BROTLI_DECODER_RESULT_NEEDS_MORE_INPUT,
    BrotliDecoderResult_BROTLI_DECODER_RESULT_NEEDS_MORE_OUTPUT,
    BrotliDecoderResult_BROTLI_DECODER_RESULT_SUCCESS, BrotliDecoderState,
    BrotliSharedDictionaryType_BROTLI_SHARED_DICTIONARY_RAW, BROTLI_FALSE,
};
use core::ptr;
use std::ptr::NonNull;

/// Owns one decoder for a single decode operation.
struct Decoder(NonNull<BrotliDecoderState>);

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: We uniquely own this successfully initialized decoder.
        unsafe { BrotliDecoderDestroyInstance(self.0.as_ptr()) }
    }
}

pub fn shared_brotli_decode_c(
    encoded: &[u8],
    shared_dictionary: Option<&[u8]>,
    max_uncompressed_length: usize,
) -> Result<Vec<u8>, DecodeError> {
    // SAFETY: Passing no allocator or deallocator selects the default pair.
    let decoder = NonNull::new(unsafe { BrotliDecoderCreateInstance(None, None, ptr::null_mut()) })
        .map(Decoder)
        .ok_or(DecodeError::InitFailure)?;

    if let Some(shared_dictionary) = shared_dictionary {
        // SAFETY: The decoder is fresh, and the borrowed dictionary remains
        // valid until the local decoder is dropped, including on early return.
        let attach_dictionary_succeeded = unsafe {
            BrotliDecoderAttachDictionary(
                decoder.0.as_ptr(),
                BrotliSharedDictionaryType_BROTLI_SHARED_DICTIONARY_RAW,
                shared_dictionary.len(),
                shared_dictionary.as_ptr(),
            )
        };
        if attach_dictionary_succeeded == BROTLI_FALSE {
            return Err(DecodeError::InvalidDictionary);
        }
    }

    let mut sink = vec![0u8; max_uncompressed_length];

    let mut next_in = encoded.as_ptr();
    let mut available_in = encoded.len();
    let mut next_out = sink.as_mut_ptr();
    let mut available_out = sink.len();
    let mut total_out = 0;

    loop {
        // SAFETY: The decoder is live. The cursors and their respective lengths
        // start at the input and output slices. Only Brotli advances them, and
        // neither slice is resized during decoding.
        let result = unsafe {
            BrotliDecoderDecompressStream(
                decoder.0.as_ptr(),
                &mut available_in,
                &mut next_in,
                &mut available_out,
                &mut next_out,
                &mut total_out,
            )
        };

        #[allow(non_upper_case_globals)]
        match result {
            BrotliDecoderResult_BROTLI_DECODER_RESULT_SUCCESS => break,
            BrotliDecoderResult_BROTLI_DECODER_RESULT_ERROR => {
                return Err(DecodeError::InvalidStream);
            }
            BrotliDecoderResult_BROTLI_DECODER_RESULT_NEEDS_MORE_INPUT if available_in == 0 => {
                // Needs more input and none is available.
                return Err(DecodeError::InvalidStream);
            }
            BrotliDecoderResult_BROTLI_DECODER_RESULT_NEEDS_MORE_OUTPUT if available_out == 0 => {
                // Needs more output space, but none is available.
                return Err(DecodeError::MaxSizeExceeded);
            }
            _ => continue,
        }
    }

    // There's is data left in the input stream, which is not allowed
    if available_in > 0 {
        return Err(DecodeError::ExcessInputData);
    }

    if total_out > sink.len() {
        return Err(DecodeError::MaxSizeExceeded);
    }

    sink.resize(total_out, 0);
    Ok(sink)
}
