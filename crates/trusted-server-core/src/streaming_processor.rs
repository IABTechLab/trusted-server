//! Unified streaming processor architecture for handling compressed and uncompressed content.
//!
//! This module provides a flexible pipeline for processing content streams with:
//! - Automatic compression/decompression handling
//! - Pluggable content processors (text replacement, HTML rewriting, etc.)
//! - Memory-efficient streaming
//! - UTF-8 boundary handling
//!
//! # Platform notes
//!
//! This module is **platform-agnostic** (verified 2026-03-31; see
//! `docs/superpowers/plans/2026-03-31-pr8-content-rewriting-verification.md`). It has zero
//! `fastly` imports. [`StreamingPipeline::process`] is generic over
//! `R: Read + W: Write` — any reader or writer works, including
//! any platform body type (which implements `std::io::Read`) or standard
//! `std::io::Cursor<&[u8]>`.
//!
//! Future adapters (Cloudflare Workers, Axum, Spin) do not need to implement any compression or
//! streaming interface. See `crate::platform` module doc for the
//! authoritative note.

pub mod finish;

use std::cell::{Cell, RefCell};
use std::io::{self, Read, Write};
use std::rc::Rc;

use brotli::Decompressor;
use brotli::enc::BrotliEncoderParams;
use brotli::enc::writer::CompressorWriter;
use error_stack::{Report, ResultExt as _};
use flate2::read::ZlibDecoder;
use flate2::write::{GzEncoder, ZlibEncoder};
use futures::future::LocalBoxFuture;

use finish::{StreamFinish, StreamFinishError, StreamFinishInput};

use crate::error::TrustedServerError;

/// Trait for streaming content processors
pub trait StreamProcessor {
    /// Process a chunk of data
    ///
    /// # Arguments
    /// * `chunk` - The data chunk to process
    /// * `is_last` - Whether this is the last chunk
    ///
    /// # Returns
    /// Processed data or error
    ///
    /// # Errors
    ///
    /// Returns an error if processing fails (e.g., I/O errors, encoding issues).
    fn process_chunk(&mut self, chunk: &[u8], is_last: bool) -> Result<Vec<u8>, io::Error>;

    /// Report whether this processor requires an asynchronous EOF driver.
    ///
    /// Must return the same value for the processor's lifetime and match the
    /// creating factory's `requires_async_finish`; drivers validate the pair
    /// on every chunk and fail the response on a mismatch. To skip optional
    /// work for one document, return `None` from [`Self::async_finish`]
    /// instead. Synchronous drivers reject this capability before consuming
    /// input.
    fn requires_async_finish(&self) -> bool {
        false
    }

    /// Return optional borrowing EOF work after synchronous stage completion.
    ///
    /// The driver retains fallback output outside the future. Implementations
    /// return promptly and perform I/O inside the future. The default creates
    /// no future. Returned output reaches downstream stages before their EOF.
    ///
    /// # Errors
    ///
    /// Callback errors discard the candidate and preserve synchronous output.
    fn async_finish<'a>(
        &'a mut self,
        _input: StreamFinishInput<'a>,
    ) -> Option<LocalBoxFuture<'a, Result<StreamFinish, Report<StreamFinishError>>>> {
        None
    }

    /// Reset the processor state (useful for reuse)
    fn reset(&mut self) {}
}

/// Compression type for the stream
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    None,
    Gzip,
    Deflate,
    Brotli,
}

impl Compression {
    /// Detect compression from content-encoding header
    #[must_use]
    pub fn from_content_encoding(encoding: &str) -> Self {
        match encoding {
            s if s.eq_ignore_ascii_case("gzip") => Self::Gzip,
            s if s.eq_ignore_ascii_case("deflate") => Self::Deflate,
            s if s.eq_ignore_ascii_case("br") => Self::Brotli,
            _ => Self::None,
        }
    }
}

/// Configuration for the streaming pipeline.
///
/// # Supported compression combinations
///
/// | Input | Output | Behavior |
/// |-------|--------|----------|
/// | None | None | Pass-through processing |
/// | Gzip | Gzip | Decompress → process → recompress |
/// | Gzip | None | Decompress → process |
/// | Deflate | Deflate | Decompress → process → recompress |
/// | Deflate | None | Decompress → process |
/// | Brotli | Brotli | Decompress → process → recompress |
/// | Brotli | None | Decompress → process |
///
/// All other combinations return an error at runtime.
pub struct PipelineConfig {
    /// Input compression type
    pub input_compression: Compression,
    /// Output compression type (usually same as input)
    pub output_compression: Compression,
    /// Chunk size for reading
    pub chunk_size: usize,
}

impl Default for PipelineConfig {
    fn default() -> Self {
        Self {
            input_compression: Compression::None,
            output_compression: Compression::None,
            chunk_size: 8192, // 8KB default
        }
    }
}

/// Main streaming pipeline that handles compression and processing
pub struct StreamingPipeline<P: StreamProcessor> {
    config: PipelineConfig,
    processor: P,
    /// Ceiling on the decoded bytes the gzip decode path may hold at once.
    /// Defaults to `usize::MAX` (unbounded); set via
    /// [`Self::with_max_pending_decoded_bytes`] on the buffered publisher path so
    /// a gzip bomb is rejected mid-decode instead of materializing its full
    /// expansion.
    max_pending_decoded_bytes: usize,
}

impl<P: StreamProcessor> StreamingPipeline<P> {
    /// Create a new streaming pipeline
    ///
    /// # Errors
    ///
    /// No errors are returned by this constructor.
    pub fn new(config: PipelineConfig, processor: P) -> Self {
        Self {
            config,
            processor,
            max_pending_decoded_bytes: usize::MAX,
        }
    }

    /// Bound how many decoded bytes the gzip decode path may hold at once.
    ///
    /// Only the gzip reader materializes decoded bytes ahead of the downstream
    /// writer; the deflate and brotli read decoders already emit into the
    /// caller's fixed-size buffer. Callers that buffer output under a configured
    /// ceiling (e.g. `publisher.max_buffered_body_bytes`) should pass that
    /// ceiling here so decode rejection cannot be preceded by a large
    /// allocation. The limit is per-step, not cumulative: the total decoded
    /// volume stays the downstream output cap's responsibility, so gzip does not
    /// reject a body the other encodings would accept.
    #[must_use]
    pub fn with_max_pending_decoded_bytes(mut self, max_pending_decoded_bytes: usize) -> Self {
        self.max_pending_decoded_bytes = max_pending_decoded_bytes;
        self
    }

    /// Process a stream from input to output
    ///
    /// Handles all supported compression transformations by wrapping the raw
    /// reader/writer in the appropriate decoder/encoder, then delegating to
    /// `Self::process_chunks`.
    ///
    /// # Errors
    ///
    /// Returns an error if the compression transformation is unsupported or if reading/writing fails.
    pub fn process<R: Read, W: Write>(
        &mut self,
        input: R,
        output: W,
    ) -> Result<(), Report<TrustedServerError>> {
        if self.processor.requires_async_finish() {
            return Err(Report::new(TrustedServerError::Proxy {
                message: "Processor requires asynchronous EOF completion".to_string(),
            }));
        }
        match (
            self.config.input_compression,
            self.config.output_compression,
        ) {
            (Compression::None, Compression::None) => self.process_chunks(input, output),
            (Compression::Gzip, Compression::Gzip) => {
                // Multi-member decoder: RFC 1952 permits concatenated gzip
                // members, so a single-member reader would stop after the first.
                // Shares `GzipStreamDecoder` with the streaming `BodyStreamDecoder`
                // gzip codec, so both paths tolerate trailing garbage after the
                // final member the same way.
                let decoder = GzipDecodeReader::new(input, self.max_pending_decoded_bytes);
                let mut encoder = GzEncoder::new(output, flate2::Compression::default());
                self.process_chunks(decoder, &mut encoder)?;
                encoder.finish().change_context(TrustedServerError::Proxy {
                    message: "Failed to finalize gzip encoder".to_owned(),
                })?;
                Ok(())
            }
            (Compression::Gzip, Compression::None) => self.process_chunks(
                GzipDecodeReader::new(input, self.max_pending_decoded_bytes),
                output,
            ),
            (Compression::Deflate, Compression::Deflate) => {
                let decoder = ZlibDecoder::new(input);
                let mut encoder = ZlibEncoder::new(output, flate2::Compression::default());
                self.process_chunks(decoder, &mut encoder)?;
                encoder.finish().change_context(TrustedServerError::Proxy {
                    message: "Failed to finalize deflate encoder".to_owned(),
                })?;
                Ok(())
            }
            (Compression::Deflate, Compression::None) => {
                self.process_chunks(ZlibDecoder::new(input), output)
            }
            (Compression::Brotli, Compression::Brotli) => {
                let decoder = Decompressor::new(input, 4096);
                let params = BrotliEncoderParams {
                    quality: 4,
                    lgwin: 22,
                    ..Default::default()
                };
                let mut encoder = CompressorWriter::with_params(output, 4096, &params);
                self.process_chunks(decoder, &mut encoder)?;
                // CompressorWriter emits the brotli stream trailer via flush(),
                // which process_chunks already called. into_inner() avoids a
                // redundant flush on drop and makes finalization explicit.
                // Note: unlike flate2's finish(), CompressorWriter has no
                // fallible finalization method — flush() is the only option.
                let _ = encoder.into_inner();
                Ok(())
            }
            (Compression::Brotli, Compression::None) => {
                self.process_chunks(Decompressor::new(input, 4096), output)
            }
            _ => Err(Report::new(TrustedServerError::Proxy {
                message: "Unsupported compression transformation".to_owned(),
            })),
        }
    }

    /// Read chunks from `reader`, pass each through the processor, and write output to `writer`.
    ///
    /// This is the single unified chunk loop used by all compression paths.
    /// The method calls `writer.flush()` before returning. For the `None → None`
    /// path this is the only finalization needed. For compressed paths, the caller
    /// must still call the encoder's type-specific finalization after this returns:
    /// - **flate2** (`GzEncoder`, `ZlibEncoder`): call `finish()` — `flush()` does
    ///   not write the gzip/deflate trailer.
    /// - **brotli** (`CompressorWriter`): `flush()` does finalize the stream, so
    ///   the caller only needs `into_inner()` to reclaim the writer.
    ///
    /// # Errors
    ///
    /// Returns an error if reading, processing, or writing any chunk fails.
    fn process_chunks<R: Read, W: Write>(
        &mut self,
        mut reader: R,
        mut writer: W,
    ) -> Result<(), Report<TrustedServerError>> {
        let mut buffer = vec![0_u8; self.config.chunk_size];

        loop {
            match reader.read(&mut buffer) {
                Ok(0) => {
                    let final_chunk = self.processor.process_chunk(&[], true).change_context(
                        TrustedServerError::Proxy {
                            message: "Failed to process final chunk".to_owned(),
                        },
                    )?;
                    if !final_chunk.is_empty() {
                        writer.write_all(&final_chunk).change_context(
                            TrustedServerError::Proxy {
                                message: "Failed to write final chunk".to_owned(),
                            },
                        )?;
                    }
                    break;
                }
                Ok(n) => {
                    let processed = self
                        .processor
                        .process_chunk(&buffer[..n], false)
                        .change_context(TrustedServerError::Proxy {
                            message: "Failed to process chunk".to_owned(),
                        })?;
                    if !processed.is_empty() {
                        writer
                            .write_all(&processed)
                            .change_context(TrustedServerError::Proxy {
                                message: "Failed to write processed chunk".to_owned(),
                            })?;
                    }
                }
                Err(e) => {
                    return Err(Report::new(TrustedServerError::Proxy {
                        message: format!("Failed to read: {e}"),
                    }));
                }
            }
        }

        writer.flush().change_context(TrustedServerError::Proxy {
            message: "Failed to flush output".to_owned(),
        })?;

        Ok(())
    }
}

/// Shared output buffer used as an [`lol_html::OutputSink`].
///
/// The `HtmlRewriter` invokes [`OutputSink::handle_chunk`] synchronously during
/// each [`HtmlRewriter::write`] call, so the buffer is drained after every
/// `process_chunk` invocation to emit output incrementally.
struct RcVecSink(Rc<RefCell<Vec<u8>>>);

impl lol_html::OutputSink for RcVecSink {
    fn handle_chunk(&mut self, chunk: &[u8]) {
        self.0.borrow_mut().extend_from_slice(chunk);
    }
}

/// Adapter to use `lol_html` [`HtmlRewriter`](lol_html::HtmlRewriter) as a [`StreamProcessor`].
///
/// Output is emitted incrementally on every [`process_chunk`](StreamProcessor::process_chunk)
/// call. Script rewriters that receive text from `lol_html` must be fragment-safe —
/// they accumulate text fragments internally until `is_last_in_text_node` is true.
///
/// The adapter is single-use: one adapter per request. Calling [`StreamProcessor::reset`]
/// is a no-op because the rewriter consumes its settings on construction.
pub struct HtmlRewriterAdapter {
    rewriter: Option<lol_html::HtmlRewriter<'static, RcVecSink>>,
    output: Rc<RefCell<Vec<u8>>>,
}

impl HtmlRewriterAdapter {
    /// Create a new HTML rewriter adapter that streams output per chunk.
    #[must_use]
    pub fn new(settings: lol_html::Settings<'static, 'static>) -> Self {
        let output = Rc::new(RefCell::new(Vec::new()));
        let sink = RcVecSink(Rc::clone(&output));
        let rewriter = lol_html::HtmlRewriter::new(settings, sink);
        Self {
            rewriter: Some(rewriter),
            output,
        }
    }
}

impl StreamProcessor for HtmlRewriterAdapter {
    fn process_chunk(&mut self, chunk: &[u8], is_last: bool) -> Result<Vec<u8>, io::Error> {
        match (&mut self.rewriter, chunk.is_empty()) {
            (Some(rewriter), false) => {
                rewriter.write(chunk).map_err(|e| {
                    log::error!("Failed to process HTML chunk: {e}");
                    io::Error::other(format!("HTML processing failed: {e}"))
                })?;
            }
            (None, false) => {
                log::warn!(
                    "HtmlRewriterAdapter: {} bytes received after finalization, data will be lost",
                    chunk.len()
                );
            }
            _ => {}
        }

        if is_last && let Some(rewriter) = self.rewriter.take() {
            rewriter.end().map_err(|e| {
                log::error!("Failed to finalize HTML: {e}");
                io::Error::other(format!("HTML finalization failed: {e}"))
            })?;
        }

        // Drain whatever lol_html produced since the last call
        Ok(std::mem::take(&mut *self.output.borrow_mut()))
    }

    /// No-op. `HtmlRewriterAdapter` is single-use: the rewriter consumes its
    /// [`Settings`](lol_html::Settings) on construction and cannot be recreated.
    /// Calling [`process_chunk`](StreamProcessor::process_chunk) after finalization
    /// (`is_last = true`) will produce empty output — the rewriter is already done.
    fn reset(&mut self) {}
}

/// Adapter to use our existing `StreamingReplacer` as a `StreamProcessor`
use crate::streaming_replacer::StreamingReplacer;

impl StreamProcessor for StreamingReplacer {
    fn process_chunk(&mut self, chunk: &[u8], is_last: bool) -> Result<Vec<u8>, io::Error> {
        Ok(self.process_chunk(chunk, is_last))
    }
}

/// Read buffer size for streaming body processing and brotli internal buffers.
/// Both the `Decompressor` and `CompressorWriter` use this value so all
/// brotli I/O layers operate on consistently-sized chunks.
pub(crate) const STREAM_CHUNK_SIZE: usize = 8192;

/// Incremental push-style decompressor for the async chunk pipeline.
///
/// Compressed bytes go in via [`Self::decode_chunk`]; decoded bytes drain
/// out of the internal buffer after every push. Write-based decoders are
/// used because the async publisher path cannot wrap a blocking `Read`.
///
/// Decoded output is capped cumulatively and the cap is enforced *during*
/// decompression, not after: the chunk source only bounds raw (still
/// compressed) bytes, and a decompression bomb can expand ~1000x past that, so
/// a small compressed chunk must not be allowed to fully expand before the
/// ceiling is checked. The gzip and brotli codecs decode into a
/// [`BoundedDecodeSink`] that errors the moment a write would exceed the limit;
/// the deflate codec charges each produced output block as it is emitted.
///
/// Every codec validates end-of-stream at [`Self::finish`] so a truncated
/// origin body errors instead of silently truncating the page: gzip via its
/// trailer checksum, brotli via `close()`, and deflate by driving
/// [`flate2::Decompress`] to its [`flate2::Status::StreamEnd`] marker (the
/// `write`-based zlib decoder accepts truncated input silently, so the deflate
/// arm drives [`flate2::Decompress`] directly). Concatenated gzip members
/// (RFC 1952) are decoded via [`GzipStreamDecoder`], which also tolerates
/// trailing garbage after the final member the way the deflate codec does.
pub(crate) struct BodyStreamDecoder {
    codec: BodyStreamDecoderCodec,
    /// Cumulative decoded byte count, shared with the codec sinks so the cap is
    /// enforced from inside the decompressor writes rather than after them.
    decoded_bytes: Rc<Cell<usize>>,
    max_decoded_bytes: usize,
}

enum BodyStreamDecoderCodec {
    None,
    Gzip(GzipStreamDecoder),
    Deflate(DeflateStreamDecoder),
    Brotli(Box<brotli::DecompressorWriter<BoundedDecodeSink>>),
}

/// A [`Write`] sink that buffers decoded bytes while enforcing a shared
/// cumulative decode budget.
///
/// The gzip and brotli decoders write their decompressed output here as they
/// process input. Rejecting the write as soon as it would push the cumulative
/// decoded total past `max_decoded_bytes` makes the cap a hard ceiling on
/// Wasm-heap growth: a decompression bomb errors before its expanded bytes are
/// buffered, rather than after a full chunk has already expanded.
struct BoundedDecodeSink {
    buffer: Vec<u8>,
    decoded_bytes: Rc<Cell<usize>>,
    max_decoded_bytes: usize,
}

impl BoundedDecodeSink {
    fn new(decoded_bytes: Rc<Cell<usize>>, max_decoded_bytes: usize) -> Self {
        Self {
            buffer: Vec::new(),
            decoded_bytes,
            max_decoded_bytes,
        }
    }
}

impl Write for BoundedDecodeSink {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let next = self
            .decoded_bytes
            .get()
            .checked_add(data.len())
            .ok_or_else(|| {
                io::Error::other("publisher origin body decoded byte count overflowed")
            })?;
        if next > self.max_decoded_bytes {
            return Err(io::Error::other(format!(
                "publisher origin body decoded size exceeded {}-byte streaming limit",
                self.max_decoded_bytes
            )));
        }
        self.decoded_bytes.set(next);
        extend_capped(&mut self.buffer, data, self.max_decoded_bytes);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The RFC 1952 gzip member magic number.
const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];

/// Push-style multi-member gzip decoder that tolerates trailing garbage.
///
/// Decodes concatenated gzip members (RFC 1952) one [`flate2::write::GzDecoder`]
/// at a time. At each member boundary the next bytes are sniffed for the gzip
/// magic number: a match starts the next member, anything else is treated as
/// trailing garbage and silently dropped — matching GNU gzip, the deflate
/// codec's tolerance, and the single-member `read::GzDecoder` the buffered
/// pipeline used before multi-member support. `flate2`'s own `MultiGzDecoder`
/// instead errors on any post-member bytes that do not parse as a new header.
///
/// Tolerance never weakens integrity checks *inside* a member: a truncated or
/// corrupt member (bad CRC, bad length, incomplete deflate stream) still fails
/// at [`Self::decode`] or [`Self::finish`]. Trailing bytes that happen to start
/// with the magic number are decoded as a member and fail if they are not one.
struct GzipStreamDecoder {
    state: GzipStreamState,
    /// The charge counter shared with the active sink, so an owner that hands
    /// decoded bytes onward can release them via [`Self::release_pending`] and
    /// turn the sink's cap into a pending-bytes bound instead of a cumulative
    /// one.
    decoded_bytes: Rc<Cell<usize>>,
}

enum GzipStreamState {
    /// Decoding a gzip member (header, deflate stream, or trailer).
    Member(Box<flate2::write::GzDecoder<BoundedDecodeSink>>),
    /// A member fully decoded and validated; sniffing whether the next bytes
    /// start another member. `magic_prefix_seen` records that the first magic
    /// byte (`0x1f`) arrived, possibly at the end of an earlier chunk.
    Boundary {
        sink: BoundedDecodeSink,
        magic_prefix_seen: bool,
    },
    /// Non-member bytes followed a completed member; all further input is
    /// dropped.
    TrailingGarbage(BoundedDecodeSink),
    /// Transient placeholder while ownership moves between states. An error
    /// raised mid-transition can leave it in place, so every arm that reads it
    /// fails (or drains empty) instead of panicking.
    Poisoned,
}

impl GzipStreamDecoder {
    fn new(decoded_bytes: Rc<Cell<usize>>, max_decoded_bytes: usize) -> Self {
        Self {
            state: GzipStreamState::Member(Box::new(flate2::write::GzDecoder::new(
                BoundedDecodeSink::new(Rc::clone(&decoded_bytes), max_decoded_bytes),
            ))),
            decoded_bytes,
        }
    }

    /// Release `len` decoded bytes from the shared charge counter.
    ///
    /// Call this when decoded bytes leave the decoder's owner for good. The
    /// counter then measures the bytes currently held rather than the total ever
    /// produced, which turns the sink's ceiling into a bound on buffered decode
    /// output instead of a cumulative decoded-input limit.
    fn release_pending(&self, len: usize) {
        self.decoded_bytes
            .set(self.decoded_bytes.get().saturating_sub(len));
    }

    /// Decode one compressed chunk, returning the decoded bytes it produced.
    ///
    /// # Errors
    ///
    /// Returns an error if a member is corrupt, its trailer fails validation,
    /// or the decoded budget is exceeded.
    fn decode(&mut self, chunk: &[u8]) -> io::Result<Vec<u8>> {
        let mut input = chunk;
        while !input.is_empty() {
            match &mut self.state {
                GzipStreamState::Member(decoder) => {
                    let consumed = decoder.write(input)?;
                    if consumed > 0 {
                        input = &input[consumed..];
                        continue;
                    }
                    // A zero-byte write on non-empty input means the member
                    // (deflate stream plus trailer) is complete: validate the
                    // trailer and start sniffing for the next member.
                    let GzipStreamState::Member(decoder) =
                        std::mem::replace(&mut self.state, GzipStreamState::Poisoned)
                    else {
                        unreachable!("state was matched as Member above");
                    };
                    let sink = decoder.finish()?;
                    self.state = GzipStreamState::Boundary {
                        sink,
                        magic_prefix_seen: false,
                    };
                }
                GzipStreamState::Boundary {
                    magic_prefix_seen, ..
                } => {
                    let expected = if *magic_prefix_seen {
                        GZIP_MAGIC[1]
                    } else {
                        GZIP_MAGIC[0]
                    };
                    if input[0] != expected {
                        self.enter_trailing_garbage();
                        continue;
                    }
                    if !*magic_prefix_seen {
                        *magic_prefix_seen = true;
                        input = &input[1..];
                        continue;
                    }
                    // Full magic number seen: start the next member, replaying
                    // the two magic bytes consumed during sniffing.
                    input = &input[1..];
                    let GzipStreamState::Boundary { sink, .. } =
                        std::mem::replace(&mut self.state, GzipStreamState::Poisoned)
                    else {
                        unreachable!("state was matched as Boundary above");
                    };
                    let mut decoder = Box::new(flate2::write::GzDecoder::new(sink));
                    decoder.write_all(&GZIP_MAGIC)?;
                    self.state = GzipStreamState::Member(decoder);
                }
                GzipStreamState::TrailingGarbage(_) => break,
                GzipStreamState::Poisoned => {
                    // A prior call errored mid-transition, leaving the state
                    // poisoned. No current caller retries after an error, but
                    // returning an error (rather than `unreachable!`, which
                    // aborts the Wasm instance) keeps a re-entrant caller safe.
                    return Err(io::Error::other(
                        "gzip decoder previously failed; stream is unusable",
                    ));
                }
            }
        }
        // `flate2::write::GzDecoder` keeps decoded output in its own 32 KiB
        // buffer and only pushes it into the sink on the *next* write or on a
        // flush. Without this flush a member whose expansion fits in that
        // buffer — a small page, or the tail of a large one — surfaces no bytes
        // until `finish`, so a streaming caller would poll the origin again
        // instead of emitting renderable content. This is a sync flush, not a
        // stream finish: member integrity is still validated by the trailer
        // check in `finish`/`try_finish`. States other than `Member` already
        // finished their decoder, so their output is in the sink.
        if let GzipStreamState::Member(decoder) = &mut self.state {
            decoder.flush()?;
        }
        Ok(self.take_decoded())
    }

    /// Finalize the stream at end of input, returning any remaining decoded bytes.
    ///
    /// # Errors
    ///
    /// Returns an error if the final member is truncated or its trailer fails
    /// validation. Trailing garbage after a completed member is not an error.
    fn finish(&mut self) -> io::Result<Vec<u8>> {
        match &mut self.state {
            GzipStreamState::Member(decoder) => {
                decoder.try_finish()?;
                Ok(std::mem::take(&mut decoder.get_mut().buffer))
            }
            GzipStreamState::Boundary {
                sink,
                magic_prefix_seen,
            } => {
                if *magic_prefix_seen {
                    log::warn!(
                        "gzip body ends with a lone trailing byte after the final member; ignoring it"
                    );
                }
                Ok(std::mem::take(&mut sink.buffer))
            }
            GzipStreamState::TrailingGarbage(sink) => Ok(std::mem::take(&mut sink.buffer)),
            GzipStreamState::Poisoned => {
                // See the `Poisoned` arm in `decode`: a prior mid-transition
                // error left the decoder unusable; error cleanly rather than
                // aborting the Wasm instance via `unreachable!`.
                Err(io::Error::other(
                    "gzip decoder previously failed; stream is unusable",
                ))
            }
        }
    }

    /// Drop the rest of the input, keeping the sink so already-decoded bytes
    /// can still be drained.
    fn enter_trailing_garbage(&mut self) {
        log::warn!("gzip body has trailing bytes after the final member; ignoring them");
        let sink = match std::mem::replace(&mut self.state, GzipStreamState::Poisoned) {
            GzipStreamState::Boundary { sink, .. } => sink,
            _ => unreachable!("trailing garbage is only entered from the boundary state"),
        };
        self.state = GzipStreamState::TrailingGarbage(sink);
    }

    /// Take the decoded bytes accumulated in the sink so far.
    fn take_decoded(&mut self) -> Vec<u8> {
        match &mut self.state {
            GzipStreamState::Member(decoder) => std::mem::take(&mut decoder.get_mut().buffer),
            GzipStreamState::Boundary { sink, .. } | GzipStreamState::TrailingGarbage(sink) => {
                std::mem::take(&mut sink.buffer)
            }
            // An empty chunk skips `decode`'s loop (and its error-returning
            // `Poisoned` arm) and lands here, so a poisoned decoder must yield
            // no bytes rather than abort the Wasm instance. `finish` still
            // errors, so a truncated body can never be reported as success.
            GzipStreamState::Poisoned => Vec::new(),
        }
    }
}

/// [`Read`] adapter that decodes multi-member gzip through [`GzipStreamDecoder`].
///
/// Used by the buffered [`StreamingPipeline`] and the buffered auction hold path
/// so both share the streaming path's trailing-garbage tolerance and multi-member
/// support instead of erroring (or dropping members) like
/// `flate2::read::MultiGzDecoder`/`GzDecoder`.
///
/// `max_pending_decoded_bytes` bounds the decoded bytes the reader may hold at
/// once — the expansion of the compressed block being decoded, plus whatever the
/// caller has not read out yet. Each block's expansion is charged against the
/// budget from inside [`GzipStreamDecoder`]'s bounded sink, so a decompression
/// bomb is rejected mid-decode rather than fully materialized before a
/// downstream writer (e.g. `BoundedWriter`) can act, while a large but honest
/// body still streams through in bounded steps. Deliberately *not* a cumulative
/// decoded-input limit: capping the total would reject a valid body whose
/// decoded input exceeds the ceiling even when the rewritten output stays under
/// it, and only the gzip encoding would be affected — the deflate and brotli
/// read decoders emit into the caller's fixed-size buffer and leave the total to
/// the downstream output cap. Pass `usize::MAX` where an upstream stage already
/// bounds the decoded size.
pub(crate) struct GzipDecodeReader<R: Read> {
    input: R,
    decoder: GzipStreamDecoder,
    raw: Vec<u8>,
    decoded: Vec<u8>,
    position: usize,
    finished: bool,
}

impl<R: Read> GzipDecodeReader<R> {
    pub(crate) fn new(input: R, max_pending_decoded_bytes: usize) -> Self {
        Self {
            input,
            decoder: GzipStreamDecoder::new(Rc::new(Cell::new(0)), max_pending_decoded_bytes),
            raw: vec![0_u8; STREAM_CHUNK_SIZE],
            decoded: Vec::new(),
            position: 0,
            finished: false,
        }
    }
}

impl<R: Read> Read for GzipDecodeReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if self.position < self.decoded.len() {
                let available = self.decoded.len() - self.position;
                let amount = available.min(buf.len());
                buf[..amount].copy_from_slice(&self.decoded[self.position..self.position + amount]);
                self.position += amount;
                // These bytes have left the reader, so they stop counting
                // against the pending-decode budget. Releasing here — rather
                // than when the sink is drained — keeps the charge covering both
                // the sink and this reader's undelivered remainder.
                self.decoder.release_pending(amount);
                return Ok(amount);
            }
            if self.finished {
                return Ok(0);
            }
            let read = self.input.read(&mut self.raw)?;
            if read == 0 {
                self.decoded = self.decoder.finish()?;
                self.finished = true;
            } else {
                self.decoded = self.decoder.decode(&self.raw[..read])?;
            }
            self.position = 0;
        }
    }
}

/// Charge `len` decoded bytes against `decoded_bytes`, erroring if the
/// cumulative total would exceed `max_decoded_bytes`.
fn charge_decoded(
    decoded_bytes: &Cell<usize>,
    max_decoded_bytes: usize,
    len: usize,
) -> Result<(), Report<TrustedServerError>> {
    let next = decoded_bytes.get().checked_add(len).ok_or_else(|| {
        Report::new(TrustedServerError::Proxy {
            message: "publisher origin body decoded byte count overflowed".to_string(),
        })
    })?;
    if next > max_decoded_bytes {
        return Err(Report::new(TrustedServerError::Proxy {
            message: format!(
                "publisher origin body decoded size exceeded {max_decoded_bytes}-byte streaming limit"
            ),
        }));
    }
    decoded_bytes.set(next);
    Ok(())
}

/// Append `data` to `output`, growing capacity with amortized doubling but
/// never past `max_decoded_bytes + 1`.
///
/// A plain `Vec` doubles on growth, so accumulating a decode up to an N-byte
/// ceiling can leave the buffer with ~2N capacity. Capping the reservation at
/// the decoded limit keeps a decompression bomb from ballooning the accumulator
/// to roughly twice the configured ceiling before the cumulative-byte charge
/// rejects it.
fn extend_capped(output: &mut Vec<u8>, data: &[u8], max_decoded_bytes: usize) {
    let needed = output.len() + data.len();
    if needed > output.capacity() {
        let target = output
            .capacity()
            .saturating_mul(2)
            .max(needed)
            .min(max_decoded_bytes.saturating_add(1))
            .max(needed);
        output.reserve_exact(target - output.len());
    }
    output.extend_from_slice(data);
}

/// Streaming zlib decoder that tracks whether the stream reached its end
/// marker, so truncated deflate bodies fail at finalization.
struct DeflateStreamDecoder {
    decompress: flate2::Decompress,
    stream_ended: bool,
    decoded_bytes: Rc<Cell<usize>>,
    max_decoded_bytes: usize,
}

impl DeflateStreamDecoder {
    fn new(decoded_bytes: Rc<Cell<usize>>, max_decoded_bytes: usize) -> Self {
        Self {
            decompress: flate2::Decompress::new(true),
            stream_ended: false,
            decoded_bytes,
            max_decoded_bytes,
        }
    }

    /// Charge `len` decoded bytes against the shared budget.
    fn charge(&self, len: usize) -> Result<(), Report<TrustedServerError>> {
        charge_decoded(&self.decoded_bytes, self.max_decoded_bytes, len)
    }

    /// The number of scratch bytes the inflater may write this step: the
    /// remaining budget plus one — so a decompression bomb produces exactly one
    /// byte past the ceiling, which [`Self::charge`] then rejects — capped at
    /// `scratch_len`.
    fn decode_window(&self, scratch_len: usize) -> usize {
        let remaining = self
            .max_decoded_bytes
            .saturating_sub(self.decoded_bytes.get());
        remaining.saturating_add(1).min(scratch_len)
    }

    /// Decode as much of `chunk` as possible, draining any output the inflater
    /// can still produce once all input is consumed.
    ///
    /// flate2 fills the output buffer up to its capacity, so a chunk that
    /// exactly fills the buffer leaves decoded bytes (and possibly the
    /// end-of-stream marker) pending with all input already consumed. The loop
    /// keeps driving the inflater — reserving more output space — until it
    /// makes no further progress, so those pending bytes are never stranded and
    /// a valid stream is not mistaken for a truncated one at `finish`.
    fn decode(&mut self, chunk: &[u8]) -> Result<Vec<u8>, Report<TrustedServerError>> {
        let mut output = Vec::new();
        let mut offset = 0usize;
        // The inflater writes into this fixed-size scratch buffer, never a
        // growing `Vec`. `decompress_vec` fills a doubled `Vec` to its full
        // capacity before the produced bytes can be charged, so a bomb could
        // materialize ~2× the cap before rejection. A fixed scratch window
        // bounded by the remaining budget produces at most one byte past the
        // ceiling per step, which `charge` rejects before it is appended.
        let mut scratch = [0_u8; STREAM_CHUNK_SIZE];
        // Trailing bytes after the zlib end marker are ignored, matching the
        // read-based decoder used by the buffered pipeline.
        while !self.stream_ended {
            let window = self.decode_window(scratch.len());
            let before_in = self.decompress.total_in();
            let before_out = self.decompress.total_out();
            let status = self
                .decompress
                .decompress(
                    &chunk[offset..],
                    &mut scratch[..window],
                    flate2::FlushDecompress::None,
                )
                .change_context(TrustedServerError::Proxy {
                    message: "Failed to decode deflate publisher body chunk".to_string(),
                })?;
            let consumed = (self.decompress.total_in() - before_in) as usize;
            let produced = (self.decompress.total_out() - before_out) as usize;
            offset += consumed;
            // Charge before appending so a bomb errors before its bytes are
            // buffered.
            self.charge(produced)?;
            extend_capped(&mut output, &scratch[..produced], self.max_decoded_bytes);
            match status {
                flate2::Status::StreamEnd => self.stream_ended = true,
                flate2::Status::Ok | flate2::Status::BufError => {
                    // The write window is always at least one byte, so no
                    // progress means the inflater is starved for input (arriving
                    // in a later chunk, or resolved at `finish`), not an
                    // exhausted output buffer.
                    if consumed == 0 && produced == 0 {
                        break;
                    }
                }
            }
        }
        Ok(output)
    }

    /// Drive the inflater to completion at end of input, draining the final
    /// decoded bytes and validating the end-of-stream marker.
    ///
    /// A valid stream whose last decoded byte exactly filled the previous
    /// output buffer still has its end marker pending here; a genuinely
    /// truncated stream makes no further progress and errors.
    fn finish(&mut self) -> Result<Vec<u8>, Report<TrustedServerError>> {
        let mut output = Vec::new();
        // Same fixed scratch buffer as `decode`: the terminal flush can still
        // expand a withheld bomb, so it must be bounded by the remaining budget
        // rather than draining into a doubling `Vec`.
        let mut scratch = [0_u8; STREAM_CHUNK_SIZE];
        while !self.stream_ended {
            let window = self.decode_window(scratch.len());
            let before_out = self.decompress.total_out();
            let status = self
                .decompress
                .decompress(&[], &mut scratch[..window], flate2::FlushDecompress::Finish)
                .change_context(TrustedServerError::Proxy {
                    message: "Failed to finalize deflate publisher body decoder".to_string(),
                })?;
            let produced = (self.decompress.total_out() - before_out) as usize;
            self.charge(produced)?;
            extend_capped(&mut output, &scratch[..produced], self.max_decoded_bytes);
            match status {
                flate2::Status::StreamEnd => self.stream_ended = true,
                flate2::Status::Ok | flate2::Status::BufError => {
                    if produced == 0 {
                        break;
                    }
                }
            }
        }
        if !self.stream_ended {
            return Err(Report::new(TrustedServerError::Proxy {
                message: "Failed to finalize deflate publisher body decoder: truncated stream"
                    .to_string(),
            }));
        }
        Ok(output)
    }
}

impl BodyStreamDecoder {
    pub(crate) fn new(compression: Compression, max_decoded_bytes: usize) -> Self {
        let decoded_bytes = Rc::new(Cell::new(0usize));
        let codec = match compression {
            Compression::None => BodyStreamDecoderCodec::None,
            Compression::Gzip => BodyStreamDecoderCodec::Gzip(GzipStreamDecoder::new(
                Rc::clone(&decoded_bytes),
                max_decoded_bytes,
            )),
            Compression::Deflate => BodyStreamDecoderCodec::Deflate(DeflateStreamDecoder::new(
                Rc::clone(&decoded_bytes),
                max_decoded_bytes,
            )),
            Compression::Brotli => {
                BodyStreamDecoderCodec::Brotli(Box::new(brotli::DecompressorWriter::new(
                    BoundedDecodeSink::new(Rc::clone(&decoded_bytes), max_decoded_bytes),
                    STREAM_CHUNK_SIZE,
                )))
            }
        };
        Self {
            codec,
            decoded_bytes,
            max_decoded_bytes,
        }
    }

    pub(crate) fn decode_chunk(
        &mut self,
        chunk: bytes::Bytes,
    ) -> Result<bytes::Bytes, Report<TrustedServerError>> {
        match &mut self.codec {
            BodyStreamDecoderCodec::None => {
                // No sink guards the pass-through path, so charge the raw chunk
                // directly against the shared budget.
                charge_decoded(&self.decoded_bytes, self.max_decoded_bytes, chunk.len())?;
                Ok(chunk)
            }
            BodyStreamDecoderCodec::Gzip(decoder) => {
                // The sink charges the decoded bytes as the decoder writes them.
                let decoded = decoder
                    .decode(&chunk)
                    .change_context(TrustedServerError::Proxy {
                        message: "Failed to decode gzip publisher body chunk".to_string(),
                    })?;
                Ok(bytes::Bytes::from(decoded))
            }
            BodyStreamDecoderCodec::Deflate(decoder) => {
                Ok(bytes::Bytes::from(decoder.decode(&chunk)?))
            }
            BodyStreamDecoderCodec::Brotli(decoder) => {
                decoder
                    .write_all(&chunk)
                    .change_context(TrustedServerError::Proxy {
                        message: "Failed to decode brotli publisher body chunk".to_string(),
                    })?;
                Ok(bytes::Bytes::from(std::mem::take(
                    &mut decoder.get_mut().buffer,
                )))
            }
        }
    }

    pub(crate) fn finish(&mut self) -> Result<Vec<u8>, Report<TrustedServerError>> {
        match &mut self.codec {
            BodyStreamDecoderCodec::None => Ok(Vec::new()),
            BodyStreamDecoderCodec::Gzip(decoder) => {
                decoder.finish().change_context(TrustedServerError::Proxy {
                    message: "Failed to finalize gzip publisher body decoder".to_string(),
                })
            }
            BodyStreamDecoderCodec::Deflate(decoder) => decoder.finish(),
            BodyStreamDecoderCodec::Brotli(decoder) => {
                // `close()` (not `flush()`): flush accepts a truncated brotli
                // stream silently, while close validates end-of-stream and
                // errors on incomplete input, matching the gzip/deflate arms.
                decoder.close().change_context(TrustedServerError::Proxy {
                    message: "Failed to finalize brotli publisher body decoder".to_string(),
                })?;
                Ok(std::mem::take(&mut decoder.get_mut().buffer))
            }
        }
    }
}

/// Incremental push-style compressor mirroring [`BodyStreamDecoder`].
///
/// Processed bytes go in via [`Self::encode_chunk`]; encoded bytes drain out
/// after every push, and [`Self::finish`] emits the stream trailer.
pub(crate) enum BodyStreamEncoder {
    None,
    Gzip(flate2::write::GzEncoder<Vec<u8>>),
    Deflate(flate2::write::ZlibEncoder<Vec<u8>>),
    Brotli(Box<brotli::enc::writer::CompressorWriter<Vec<u8>>>),
}

fn new_brotli_vec_encoder() -> brotli::enc::writer::CompressorWriter<Vec<u8>> {
    let params = brotli::enc::BrotliEncoderParams {
        quality: 4,
        lgwin: 22,
        ..Default::default()
    };
    brotli::enc::writer::CompressorWriter::with_params(Vec::new(), STREAM_CHUNK_SIZE, &params)
}

impl BodyStreamEncoder {
    pub(crate) fn new(compression: Compression) -> Self {
        match compression {
            Compression::None => Self::None,
            Compression::Gzip => Self::Gzip(flate2::write::GzEncoder::new(
                Vec::new(),
                flate2::Compression::default(),
            )),
            Compression::Deflate => Self::Deflate(flate2::write::ZlibEncoder::new(
                Vec::new(),
                flate2::Compression::default(),
            )),
            Compression::Brotli => Self::Brotli(Box::new(new_brotli_vec_encoder())),
        }
    }

    pub(crate) fn encode_chunk(
        &mut self,
        chunk: Vec<u8>,
    ) -> Result<Vec<u8>, Report<TrustedServerError>> {
        match self {
            // Identity encoding passes the processed chunk through untouched.
            Self::None => Ok(chunk),
            Self::Gzip(encoder) => {
                encoder
                    .write_all(&chunk)
                    .change_context(TrustedServerError::Proxy {
                        message: "Failed to encode gzip publisher body chunk".to_string(),
                    })?;
                // Sync-flush so the bytes written so far are byte-aligned and
                // decodable now; `write_all` alone leaves them buffered inside
                // the codec, withholding all output until `finish()` and
                // defeating progressive rendering. `flush()` does not emit the
                // gzip trailer — `finish()` still does.
                encoder.flush().change_context(TrustedServerError::Proxy {
                    message: "Failed to flush gzip publisher body chunk".to_string(),
                })?;
                Ok(std::mem::take(encoder.get_mut()))
            }
            Self::Deflate(encoder) => {
                encoder
                    .write_all(&chunk)
                    .change_context(TrustedServerError::Proxy {
                        message: "Failed to encode deflate publisher body chunk".to_string(),
                    })?;
                // Sync-flush the deflate codec for the same reason as gzip: make
                // the chunk decodable now without writing the stream trailer.
                encoder.flush().change_context(TrustedServerError::Proxy {
                    message: "Failed to flush deflate publisher body chunk".to_string(),
                })?;
                Ok(std::mem::take(encoder.get_mut()))
            }
            Self::Brotli(encoder) => {
                encoder
                    .write_all(&chunk)
                    .change_context(TrustedServerError::Proxy {
                        message: "Failed to encode brotli publisher body chunk".to_string(),
                    })?;
                // `flush()` emits a brotli flush marker (`BROTLI_OPERATION_FLUSH`)
                // so the chunk decodes now; the stream is not finished, so
                // `finish()` (`into_inner`, `BROTLI_OPERATION_FINISH`) still
                // writes the terminating metadata block afterwards.
                encoder.flush().change_context(TrustedServerError::Proxy {
                    message: "Failed to flush brotli publisher body chunk".to_string(),
                })?;
                Ok(std::mem::take(encoder.get_mut()))
            }
        }
    }

    /// Emits the encoder trailer. Consumes the codec state (the encoder
    /// becomes identity afterwards); terminal — call once at end of stream.
    pub(crate) fn finish(&mut self) -> Result<Vec<u8>, Report<TrustedServerError>> {
        match std::mem::replace(self, Self::None) {
            Self::None => Ok(Vec::new()),
            Self::Gzip(encoder) => encoder.finish().change_context(TrustedServerError::Proxy {
                message: "Failed to finalize gzip publisher body encoder".to_string(),
            }),
            Self::Deflate(encoder) => encoder.finish().change_context(TrustedServerError::Proxy {
                message: "Failed to finalize deflate publisher body encoder".to_string(),
            }),
            Self::Brotli(encoder) => Ok((*encoder).into_inner()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::streaming_replacer::{Replacement, StreamingReplacer};

    /// Decode `encoded` with a streaming decoder that is flushed but never
    /// finished, mirroring how a browser decodes bytes received so far while
    /// the response body is still open.
    fn decode_without_finish(compression: Compression, encoded: &[u8]) -> Vec<u8> {
        match compression {
            Compression::None => encoded.to_vec(),
            Compression::Gzip => {
                let mut decoder = flate2::write::MultiGzDecoder::new(Vec::new());
                decoder.write_all(encoded).expect("should write gzip bytes");
                decoder.flush().expect("should flush gzip decoder");
                decoder.get_ref().clone()
            }
            Compression::Deflate => {
                let mut decoder = flate2::write::ZlibDecoder::new(Vec::new());
                decoder
                    .write_all(encoded)
                    .expect("should write deflate bytes");
                decoder.flush().expect("should flush deflate decoder");
                decoder.get_ref().clone()
            }
            Compression::Brotli => {
                let mut decoder = brotli::DecompressorWriter::new(Vec::new(), STREAM_CHUNK_SIZE);
                decoder
                    .write_all(encoded)
                    .expect("should write brotli bytes");
                decoder.flush().expect("should flush brotli decoder");
                decoder.get_ref().clone()
            }
        }
    }

    #[test]
    fn body_stream_encoder_emits_decodable_chunk_before_finish() {
        // A single origin chunk arrives and the origin then stays pending
        // (no EOF, so `finish()` is never called). Every compressed codec must
        // already emit browser-decodable output for that chunk, otherwise the
        // client stalls on an empty stream (or a bare gzip header) until the
        // whole origin transfer completes — the FCP regression from #849.
        let prefix = b"<html><head><title>Example</title></head><body><p>hello</p>";
        for compression in [Compression::Gzip, Compression::Deflate, Compression::Brotli] {
            let mut encoder = BodyStreamEncoder::new(compression);
            let encoded = encoder
                .encode_chunk(prefix.to_vec())
                .expect("should encode the first chunk");

            assert!(
                !encoded.is_empty(),
                "{compression:?}: first chunk must be emitted, not withheld until finish()"
            );

            // The pre-finish output must already decode to the document prefix.
            let decoded = decode_without_finish(compression, &encoded);
            assert_eq!(
                decoded.as_slice(),
                prefix.as_slice(),
                "{compression:?}: flushed chunk must decode to the prefix before finish()"
            );
        }
    }

    #[test]
    fn body_stream_decoder_enforces_cumulative_decoded_cap() {
        let compressed = {
            let mut encoder =
                flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            encoder
                .write_all(&vec![b'a'; 64 * 1024])
                .expect("should write gzip test input");
            encoder.finish().expect("should finish gzip encoding")
        };
        assert!(
            compressed.len() < 1024,
            "test precondition: compressed input must stay small"
        );
        let mut decoder = BodyStreamDecoder::new(Compression::Gzip, 1024);

        let err = decoder
            .decode_chunk(bytes::Bytes::from(compressed))
            .expect_err("decoded expansion past the cap must fail");

        assert!(
            format!("{err:?}").contains("decoded size exceeded"),
            "should report the cumulative decoded cap: {err:?}"
        );
    }

    #[test]
    fn body_stream_decoder_rejects_truncated_deflate_stream() {
        let compressed = {
            let mut encoder =
                flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
            encoder
                .write_all(b"deflate payload that spans more than one deflate block boundary")
                .expect("should write deflate test input");
            encoder.finish().expect("should finish deflate encoding")
        };
        let truncated = &compressed[..compressed.len() / 2];
        let mut decoder = BodyStreamDecoder::new(Compression::Deflate, usize::MAX);
        decoder
            .decode_chunk(bytes::Bytes::copy_from_slice(truncated))
            .expect("partial deflate input should decode incrementally");

        let err = decoder
            .finish()
            .expect_err("truncated deflate stream must fail at finalization");

        assert!(
            format!("{err:?}").contains("truncated stream"),
            "should report the missing deflate end marker: {err:?}"
        );
    }

    #[test]
    fn body_stream_decoder_ignores_deflate_trailing_bytes() {
        let compressed = {
            let mut encoder =
                flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
            encoder
                .write_all(b"deflate payload")
                .expect("should write deflate test input");
            encoder.finish().expect("should finish deflate encoding")
        };
        let mut with_trailing = compressed;
        with_trailing.extend_from_slice(b"junk");
        let mut decoder = BodyStreamDecoder::new(Compression::Deflate, usize::MAX);

        let decoded = decoder
            .decode_chunk(bytes::Bytes::from(with_trailing))
            .expect("complete deflate stream should decode");
        decoder
            .finish()
            .expect("trailing bytes after the end marker should be ignored");

        assert_eq!(
            decoded.as_ref(),
            b"deflate payload",
            "should decode the payload and drop trailing junk"
        );
    }

    #[test]
    fn body_stream_decoder_decodes_deflate_filling_output_buffer_exactly() {
        // A decoded length one byte past the decoder's internal output buffer
        // (`STREAM_CHUNK_SIZE`) hits the boundary where flate2 consumes all
        // input while exactly filling the output buffer and returns
        // `Status::Ok` with the stream-end marker still pending. The decoder
        // must drive the inflater to completion instead of reporting a
        // truncated stream.
        let payload = vec![b'a'; STREAM_CHUNK_SIZE + 1];
        let compressed = {
            let mut encoder =
                flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
            encoder
                .write_all(&payload)
                .expect("should write deflate test input");
            encoder.finish().expect("should finish deflate encoding")
        };
        let mut decoder = BodyStreamDecoder::new(Compression::Deflate, usize::MAX);

        let mut decoded = decoder
            .decode_chunk(bytes::Bytes::from(compressed))
            .expect("complete deflate stream should decode")
            .to_vec();
        decoded.extend(
            decoder
                .finish()
                .expect("a complete deflate stream must not report truncation"),
        );

        assert_eq!(
            decoded, payload,
            "should decode the full payload across the output-buffer boundary"
        );
    }

    #[test]
    fn body_stream_decoder_decodes_deflate_split_across_many_chunks() {
        let payload = vec![b'x'; STREAM_CHUNK_SIZE * 3 + 7];
        let compressed = {
            let mut encoder =
                flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
            encoder
                .write_all(&payload)
                .expect("should write deflate test input");
            encoder.finish().expect("should finish deflate encoding")
        };
        let mut decoder = BodyStreamDecoder::new(Compression::Deflate, usize::MAX);

        let mut decoded = Vec::new();
        // Feed the compressed stream a few bytes at a time to exercise many
        // input split points, including splits inside the end-of-stream marker.
        for piece in compressed.chunks(3) {
            decoded.extend(
                decoder
                    .decode_chunk(bytes::Bytes::copy_from_slice(piece))
                    .expect("partial deflate input should decode incrementally"),
            );
        }
        decoded.extend(
            decoder
                .finish()
                .expect("a complete deflate stream must finalize"),
        );

        assert_eq!(
            decoded, payload,
            "should decode the full payload regardless of input split points"
        );
    }

    fn zlib_compress(data: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
        encoder
            .write_all(data)
            .expect("should write deflate test input");
        encoder.finish().expect("should finish deflate encoding")
    }

    #[test]
    fn deflate_decode_caps_buffer_capacity_at_decoded_limit() {
        // Regression for the ~2× allocation: `decompress_vec` doubled the output
        // `Vec` and let the inflater fill the doubled capacity before the cap
        // check ran, so a 16 MiB limit peaked at 32 MiB. The fixed-scratch
        // decoder must decode a body sitting exactly at the cap without letting
        // its accumulator balloon toward twice the ceiling.
        let cap = STREAM_CHUNK_SIZE * 16;
        let payload = vec![b'a'; cap];
        let compressed = zlib_compress(&payload);
        let mut decoder = DeflateStreamDecoder::new(Rc::new(Cell::new(0)), cap);

        let decoded = decoder
            .decode(&compressed)
            .expect("a body exactly at the cap must decode");

        assert_eq!(decoded.len(), cap, "should decode the whole payload");
        assert!(
            decoded.capacity() <= cap + STREAM_CHUNK_SIZE,
            "decode buffer must not balloon toward ~2× the cap: cap={cap} capacity={}",
            decoded.capacity()
        );
    }

    #[test]
    fn deflate_decode_rejects_bomb_before_expanding_past_limit() {
        // A tiny compressed input that expands to far more than twice the cap
        // must be rejected by the cumulative charge, not decoded in full first.
        let cap = STREAM_CHUNK_SIZE * 16;
        let bomb = zlib_compress(&vec![0_u8; cap * 64]);
        assert!(
            bomb.len() < cap,
            "test precondition: the bomb's compressed form must stay well under the cap"
        );
        let mut decoder = DeflateStreamDecoder::new(Rc::new(Cell::new(0)), cap);

        let err = decoder
            .decode(&bomb)
            .expect_err("a bomb expanding past the cap must error");

        assert!(
            format!("{err:?}").contains("decoded size exceeded"),
            "should report the cumulative decoded cap: {err:?}"
        );
    }

    fn gzip_member(data: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder
            .write_all(data)
            .expect("should write gzip test input");
        encoder.finish().expect("should finish gzip encoding")
    }

    #[test]
    fn body_stream_decoder_emits_small_gzip_member_before_finish() {
        // `flate2::write::GzDecoder` holds decoded output in a 32 KiB internal
        // buffer that drains only on the next write or on a flush, so a page
        // whose whole expansion fits there surfaced zero bytes from
        // `decode_chunk`. The streaming caller then polled the origin again
        // instead of emitting content, and the document reached the client only
        // at `finish` — after origin EOF, and on the publisher hold path after
        // auction collection.
        let document = b"<html><head></head><body>small page</body></html>";
        let mut decoder = BodyStreamDecoder::new(Compression::Gzip, usize::MAX);

        let decoded = decoder
            .decode_chunk(bytes::Bytes::from(gzip_member(document)))
            .expect("a complete small gzip member must decode");

        assert_eq!(
            decoded.as_ref(),
            document,
            "the first chunk must release the decoded document instead of withholding it until finish"
        );
        assert!(
            decoder
                .finish()
                .expect("a complete gzip member must finalize")
                .is_empty(),
            "finish must have nothing left to emit once the chunk released it"
        );
    }

    #[test]
    fn gzip_decode_reader_rejects_bomb_before_materializing_past_limit() {
        // A tiny gzip member expanding far past the cap must be rejected by the
        // reader's bounded sink mid-decode. Before this bound the reader used a
        // `usize::MAX` budget and decoded the whole compressed block into its
        // buffer (several MiB) before any downstream writer could reject it.
        let cap = STREAM_CHUNK_SIZE;
        let bomb = gzip_member(&vec![0_u8; cap * 512]);
        assert!(
            bomb.len() < cap,
            "test precondition: the compressed bomb must stay under the cap"
        );
        let mut reader = GzipDecodeReader::new(std::io::Cursor::new(bomb), cap);

        let mut sink = Vec::new();
        let err = std::io::copy(&mut reader, &mut sink)
            .expect_err("a gzip bomb expanding past the cap must error");

        assert!(
            err.to_string().contains("decoded size exceeded"),
            "should report the pending decoded cap: {err}"
        );
        assert!(
            sink.len() <= cap,
            "no more than the cap may be emitted before rejection: {} bytes",
            sink.len()
        );
    }

    /// Deterministic pseudo-random bytes (xorshift64). gzip cannot compress
    /// these, so a member of them spans several source reads and each read
    /// expands by roughly the read size.
    fn incompressible_bytes(len: usize) -> Vec<u8> {
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state >> 24) as u8
            })
            .collect()
    }

    #[test]
    fn gzip_decode_reader_streams_body_larger_than_the_pending_cap() {
        // The cap bounds the decoded bytes held at once, not the cumulative
        // decoded input. While it was cumulative it made the buffered adapters'
        // configured output ceiling behave as a gzip-only decoded-input limit: a
        // valid body whose decode exceeded it failed even when the rewritten
        // output would have fit, and the identity, deflate and brotli paths
        // accepted the same body.
        let cap = STREAM_CHUNK_SIZE * 4;
        let document = incompressible_bytes(STREAM_CHUNK_SIZE * 32);
        let compressed = gzip_member(&document);
        assert!(
            compressed.len() > cap,
            "test precondition: the member must span several source reads, got {} bytes",
            compressed.len()
        );
        let mut reader = GzipDecodeReader::new(std::io::Cursor::new(compressed), cap);

        let mut decoded = Vec::new();
        std::io::copy(&mut reader, &mut decoded)
            .expect("a valid body decoding past the cap must still stream through");

        assert_eq!(
            decoded, document,
            "should decode every byte of a body larger than the pending cap"
        );
    }

    #[test]
    fn bounded_decode_sink_caps_buffer_capacity_at_decoded_limit() {
        // Companion to `deflate_decode_caps_buffer_capacity_at_decoded_limit`
        // for the sink the gzip and brotli decoders write through. It charged
        // the budget correctly but appended with a plain `extend_from_slice`, so
        // `Vec` doubling could commit ~2× the ceiling of Wasm heap while the
        // decoded total still sat under the cap. The cap is deliberately off a
        // doubling boundary: the last block lands past 128 KiB of capacity, so
        // an uncapped reservation jumps to 256 KiB.
        let cap = STREAM_CHUNK_SIZE * 20 + 1;
        let mut sink = BoundedDecodeSink::new(Rc::new(Cell::new(0)), cap);
        let block = vec![b'a'; STREAM_CHUNK_SIZE];

        for _ in 0..20 {
            let written = sink
                .write(&block)
                .expect("writes under the cap must succeed");
            assert_eq!(
                written, STREAM_CHUNK_SIZE,
                "a write under the cap must buffer the whole block"
            );
        }

        assert_eq!(
            sink.buffer.len(),
            STREAM_CHUNK_SIZE * 20,
            "every write under the cap should be buffered"
        );
        assert!(
            sink.buffer.capacity() <= cap + 1,
            "decode sink must not balloon toward ~2× the cap: cap={cap} capacity={}",
            sink.buffer.capacity()
        );
    }

    #[test]
    fn gzip_decode_of_empty_chunk_on_poisoned_decoder_yields_no_bytes() {
        // `decode`'s error-returning `Poisoned` arm lives inside the
        // `while !input.is_empty()` loop, so an empty chunk — which
        // `BodyChunkSource` may legally yield — skipped it and reached
        // `take_decoded`, whose `unreachable!` aborts the Wasm instance.
        let mut decoder = GzipStreamDecoder::new(Rc::new(Cell::new(0)), usize::MAX);
        decoder.state = GzipStreamState::Poisoned;

        let decoded = decoder
            .decode(&[])
            .expect("an empty chunk must not fail on a poisoned decoder");

        assert!(
            decoded.is_empty(),
            "a poisoned decoder must drain no bytes: {} byte(s)",
            decoded.len()
        );
        assert!(
            decoder.finish().is_err(),
            "finalizing a poisoned decoder must still fail, so a truncated body \
             is never reported as success"
        );
    }

    #[test]
    fn body_stream_decoder_decodes_multi_member_gzip_single_chunk() {
        let mut compressed = gzip_member(b"first member ");
        compressed.extend(gzip_member(b"second member"));
        let mut decoder = BodyStreamDecoder::new(Compression::Gzip, usize::MAX);

        let mut decoded = decoder
            .decode_chunk(bytes::Bytes::from(compressed))
            .expect("a multi-member gzip body must decode all members")
            .to_vec();
        decoded.extend(
            decoder
                .finish()
                .expect("a multi-member gzip body must finalize"),
        );

        assert_eq!(
            decoded, b"first member second member",
            "should concatenate the decoded output of every gzip member"
        );
    }

    #[test]
    fn body_stream_decoder_decodes_multi_member_gzip_split_across_chunks() {
        let mut compressed = gzip_member(b"alpha");
        compressed.extend(gzip_member(b"omega"));
        let mut decoder = BodyStreamDecoder::new(Compression::Gzip, usize::MAX);

        let mut decoded = Vec::new();
        for piece in compressed.chunks(4) {
            decoded.extend(
                decoder
                    .decode_chunk(bytes::Bytes::copy_from_slice(piece))
                    .expect("multi-member gzip should decode across chunk boundaries"),
            );
        }
        decoded.extend(
            decoder
                .finish()
                .expect("a multi-member gzip body must finalize"),
        );

        assert_eq!(
            decoded, b"alphaomega",
            "should decode both gzip members split across chunk boundaries"
        );
    }

    #[test]
    fn body_stream_decoder_ignores_gzip_trailing_bytes() {
        let mut with_trailing = gzip_member(b"gzip payload");
        with_trailing.extend_from_slice(b"junk");
        let mut decoder = BodyStreamDecoder::new(Compression::Gzip, usize::MAX);

        let mut decoded = decoder
            .decode_chunk(bytes::Bytes::from(with_trailing))
            .expect("complete gzip member should decode")
            .to_vec();
        decoded.extend(
            decoder
                .finish()
                .expect("trailing bytes after the final member should be ignored"),
        );

        assert_eq!(
            decoded, b"gzip payload",
            "should decode the payload and drop trailing junk"
        );
    }

    #[test]
    fn body_stream_decoder_ignores_gzip_trailing_bytes_split_across_chunks() {
        let mut with_trailing = gzip_member(b"first member ");
        with_trailing.extend(gzip_member(b"second member"));
        with_trailing.extend_from_slice(b"trailing garbage");
        let mut decoder = BodyStreamDecoder::new(Compression::Gzip, usize::MAX);

        let mut decoded = Vec::new();
        // Small pieces exercise every split point, including inside the
        // member boundary sniff and inside the garbage itself.
        for piece in with_trailing.chunks(3) {
            decoded.extend(
                decoder
                    .decode_chunk(bytes::Bytes::copy_from_slice(piece))
                    .expect("gzip members followed by garbage should decode"),
            );
        }
        decoded.extend(
            decoder
                .finish()
                .expect("trailing bytes after the final member should be ignored"),
        );

        assert_eq!(
            decoded, b"first member second member",
            "should decode every member and drop the trailing garbage"
        );
    }

    #[test]
    fn body_stream_decoder_ignores_gzip_lone_trailing_magic_prefix_byte() {
        // A single 0x1f after the final member could be the start of another
        // member; at end of input it must be treated as garbage, not an error.
        let mut with_trailing = gzip_member(b"gzip payload");
        with_trailing.push(0x1f);
        let mut decoder = BodyStreamDecoder::new(Compression::Gzip, usize::MAX);

        let decoded = decoder
            .decode_chunk(bytes::Bytes::from(with_trailing))
            .expect("complete gzip member should decode");
        decoder
            .finish()
            .expect("a lone trailing magic prefix byte should be ignored");

        assert_eq!(
            decoded.as_ref(),
            b"gzip payload",
            "should decode the payload and drop the lone trailing byte"
        );
    }

    #[test]
    fn body_stream_decoder_rejects_trailing_bytes_resembling_gzip_member() {
        // Trailing bytes that start with the gzip magic number are decoded as
        // a member, so a corrupt pseudo-member still fails: tolerance is
        // best-effort and never accepts data that claims to be a member.
        let mut with_trailing = gzip_member(b"gzip payload");
        with_trailing.extend_from_slice(&[0x1f, 0x8b, b'j', b'u', b'n', b'k']);
        let mut decoder = BodyStreamDecoder::new(Compression::Gzip, usize::MAX);

        let result = decoder
            .decode_chunk(bytes::Bytes::from(with_trailing))
            .and_then(|_| decoder.finish().map(|_| ()));

        let err = result.expect_err("garbage that resembles a gzip member must fail");
        assert!(
            format!("{err:?}").contains("gzip"),
            "should report a gzip decode failure: {err:?}"
        );
    }

    #[test]
    fn body_stream_decoder_rejects_truncated_gzip_stream() {
        let compressed = gzip_member(b"gzip payload that spans more than one deflate block");
        let truncated = &compressed[..compressed.len() / 2];
        let mut decoder = BodyStreamDecoder::new(Compression::Gzip, usize::MAX);
        decoder
            .decode_chunk(bytes::Bytes::copy_from_slice(truncated))
            .expect("partial gzip input should decode incrementally");

        let err = decoder
            .finish()
            .expect_err("a truncated gzip member must fail at finalization");
        assert!(
            format!("{err:?}").contains("finalize gzip"),
            "should report the gzip finalization failure: {err:?}"
        );
    }

    /// Verify that `lol_html` fragments text nodes when input chunks split
    /// mid-text-node. Script rewriters must be fragment-safe — they accumulate
    /// text fragments internally until `is_last_in_text_node` is true.
    #[test]
    fn lol_html_fragments_text_across_chunk_boundaries() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let fragments: Rc<RefCell<Vec<(String, bool)>>> = Rc::new(RefCell::new(Vec::new()));
        let fragments_clone = Rc::clone(&fragments);

        let mut rewriter = lol_html::HtmlRewriter::new(
            lol_html::Settings {
                element_content_handlers: vec![lol_html::text!("script", move |text| {
                    fragments_clone
                        .borrow_mut()
                        .push((text.as_str().to_owned(), text.last_in_text_node()));
                    Ok(())
                })],
                ..lol_html::Settings::default()
            },
            |_chunk: &[u8]| {},
        );

        // Split "googletagmanager.com/gtm.js" across two chunks
        rewriter
            .write(b"<script>google")
            .expect("should write chunk1");
        rewriter
            .write(b"tagmanager.com/gtm.js</script>")
            .expect("should write chunk2");
        rewriter.end().expect("should end");

        let frags = fragments.borrow();
        // lol_html should emit at least 2 text fragments since input was split
        assert!(
            frags.len() >= 2,
            "should fragment text across chunk boundaries, got {} fragments: {:?}",
            frags.len(),
            *frags
        );
        // No single fragment should contain the full domain
        assert!(
            !frags
                .iter()
                .any(|(text, _)| text.contains("googletagmanager.com")),
            "no individual fragment should contain the full domain when split across chunks: {:?}",
            *frags
        );
    }

    #[test]
    fn test_uncompressed_pipeline() {
        let replacer = StreamingReplacer::new(vec![Replacement {
            find: "hello".to_owned(),
            replace_with: "hi".to_owned(),
        }]);

        let config = PipelineConfig::default();
        let mut pipeline = StreamingPipeline::new(config, replacer);

        let input = b"hello world";
        let mut output = Vec::new();

        pipeline
            .process(&input[..], &mut output)
            .expect("pipeline should process uncompressed input");

        assert_eq!(
            String::from_utf8(output).expect("output should be valid UTF-8"),
            "hi world"
        );
    }

    #[test]
    fn test_compression_detection() {
        assert_eq!(
            Compression::from_content_encoding("gzip"),
            Compression::Gzip
        );
        assert_eq!(
            Compression::from_content_encoding("GZIP"),
            Compression::Gzip
        );
        assert_eq!(
            Compression::from_content_encoding("deflate"),
            Compression::Deflate
        );
        assert_eq!(
            Compression::from_content_encoding("br"),
            Compression::Brotli
        );
        assert_eq!(
            Compression::from_content_encoding("identity"),
            Compression::None
        );
        assert_eq!(Compression::from_content_encoding(""), Compression::None);
    }

    #[test]
    fn test_html_rewriter_adapter_streams_incrementally() {
        use lol_html::{Settings, element};

        // Create a simple HTML rewriter that replaces text
        let settings = Settings {
            element_content_handlers: vec![element!("p", |el| {
                el.set_inner_content("replaced", lol_html::html_content::ContentType::Text);
                Ok(())
            })],
            ..Settings::default()
        };

        let mut adapter = HtmlRewriterAdapter::new(settings);

        let chunk1 = b"<html><body>";
        let result1 = adapter
            .process_chunk(chunk1, false)
            .expect("should process chunk1");

        let chunk2 = b"<p>original</p>";
        let result2 = adapter
            .process_chunk(chunk2, false)
            .expect("should process chunk2");

        let chunk3 = b"</body></html>";
        let result3 = adapter
            .process_chunk(chunk3, true)
            .expect("should process final chunk");

        // Concatenate all outputs and verify the final HTML is correct
        let mut all_output = result1;
        all_output.extend_from_slice(&result2);
        all_output.extend_from_slice(&result3);

        assert!(
            !all_output.is_empty(),
            "should produce non-empty concatenated output"
        );

        let output = String::from_utf8(all_output).expect("output should be valid UTF-8");
        assert!(
            output.contains("replaced"),
            "should have replaced content in concatenated output"
        );
        assert!(
            output.contains("<html>"),
            "should have complete HTML in concatenated output"
        );
    }

    #[test]
    fn test_html_rewriter_adapter_handles_large_input() {
        use lol_html::Settings;

        let settings = Settings::default();
        let mut adapter = HtmlRewriterAdapter::new(settings);

        // Create a large HTML document
        let mut large_html = String::from("<html><body>");
        for i in 0..1000 {
            large_html.push_str(&format!("<p>Paragraph {i}</p>"));
        }
        large_html.push_str("</body></html>");

        // Process in chunks and collect all output
        let chunk_size = 1024;
        let bytes = large_html.as_bytes();
        let mut chunks = bytes.chunks(chunk_size).peekable();
        let mut all_output = Vec::new();

        while let Some(chunk) = chunks.next() {
            let is_last = chunks.peek().is_none();
            let result = adapter
                .process_chunk(chunk, is_last)
                .expect("should process chunk");
            all_output.extend_from_slice(&result);
        }

        assert!(
            !all_output.is_empty(),
            "should produce non-empty output for large document"
        );

        let output = String::from_utf8(all_output).expect("output should be valid UTF-8");
        assert!(
            output.contains("Paragraph 999"),
            "should contain all content from large document"
        );
    }

    #[test]
    fn test_html_rewriter_adapter_reset_then_finalize() {
        use lol_html::Settings;

        let settings = Settings::default();
        let mut adapter = HtmlRewriterAdapter::new(settings);

        let result1 = adapter
            .process_chunk(b"<html><body>test</body></html>", false)
            .expect("should process html");

        // reset() is a documented no-op — adapter is single-use
        adapter.reset();

        // Finalize still works; the rewriter is still alive
        let result2 = adapter
            .process_chunk(b"", true)
            .expect("should finalize after reset");

        let mut all_output = result1;
        all_output.extend_from_slice(&result2);
        let output = String::from_utf8(all_output).expect("output should be valid UTF-8");
        assert!(
            output.contains("test"),
            "should produce correct output despite no-op reset"
        );
    }

    #[test]
    fn test_deflate_round_trip_produces_valid_output() {
        // Verify that deflate-to-deflate produces valid output that decompresses
        // correctly, confirming that encoder finalization works.
        use flate2::read::ZlibDecoder;
        use flate2::write::ZlibEncoder;
        use std::io::{Read as _, Write as _};

        let input_data = b"<html><body>hello world</body></html>";

        // Compress input
        let mut compressed_input = Vec::new();
        {
            let mut enc = ZlibEncoder::new(&mut compressed_input, flate2::Compression::default());
            enc.write_all(input_data)
                .expect("should compress test input");
            enc.finish().expect("should finish compression");
        }

        let replacer = StreamingReplacer::new(vec![Replacement {
            find: "hello".to_owned(),
            replace_with: "hi".to_owned(),
        }]);

        let config = PipelineConfig {
            input_compression: Compression::Deflate,
            output_compression: Compression::Deflate,
            chunk_size: 8192,
        };

        let mut pipeline = StreamingPipeline::new(config, replacer);
        let mut output = Vec::new();

        pipeline
            .process(&*compressed_input, &mut output)
            .expect("should process deflate-to-deflate");

        // Decompress output and verify correctness
        let mut decompressed = Vec::new();
        ZlibDecoder::new(&*output)
            .read_to_end(&mut decompressed)
            .expect("should decompress output \u{2014} implies encoder was finalized correctly");

        assert_eq!(
            String::from_utf8(decompressed).expect("should be valid UTF-8"),
            "<html><body>hi world</body></html>",
            "should have replaced content through deflate round-trip"
        );
    }

    #[test]
    fn test_gzip_to_gzip_produces_correct_output() {
        use flate2::read::GzDecoder;
        use flate2::write::GzEncoder;
        use std::io::{Read as _, Write as _};

        // Arrange
        let input_data = b"<html><body>hello world</body></html>";

        let mut compressed_input = Vec::new();
        {
            let mut enc = GzEncoder::new(&mut compressed_input, flate2::Compression::default());
            enc.write_all(input_data)
                .expect("should compress test input");
            enc.finish().expect("should finish compression");
        }

        let replacer = StreamingReplacer::new(vec![Replacement {
            find: "hello".to_owned(),
            replace_with: "hi".to_owned(),
        }]);

        let config = PipelineConfig {
            input_compression: Compression::Gzip,
            output_compression: Compression::Gzip,
            chunk_size: 8192,
        };

        let mut pipeline = StreamingPipeline::new(config, replacer);
        let mut output = Vec::new();

        // Act
        pipeline
            .process(&*compressed_input, &mut output)
            .expect("should process gzip-to-gzip");

        // Assert
        let mut decompressed = Vec::new();
        GzDecoder::new(&*output)
            .read_to_end(&mut decompressed)
            .expect("should decompress output \u{2014} implies encoder was finalized correctly");

        assert_eq!(
            String::from_utf8(decompressed).expect("should be valid UTF-8"),
            "<html><body>hi world</body></html>",
            "should have replaced content through gzip round-trip"
        );
    }

    #[test]
    fn test_gzip_pipeline_ignores_trailing_bytes_after_final_member() {
        use flate2::read::GzDecoder;
        use std::io::Read as _;

        // Arrange
        let mut compressed_input = gzip_member(b"<html><body>hello world</body></html>");
        compressed_input.extend_from_slice(b"junk");

        let replacer = StreamingReplacer::new(vec![Replacement {
            find: "hello".to_owned(),
            replace_with: "hi".to_owned(),
        }]);

        let config = PipelineConfig {
            input_compression: Compression::Gzip,
            output_compression: Compression::Gzip,
            chunk_size: 8192,
        };

        let mut pipeline = StreamingPipeline::new(config, replacer);
        let mut output = Vec::new();

        // Act
        pipeline
            .process(&*compressed_input, &mut output)
            .expect("trailing bytes after the final gzip member should be ignored");

        // Assert
        let mut decompressed = Vec::new();
        GzDecoder::new(&*output)
            .read_to_end(&mut decompressed)
            .expect("should decompress output");

        assert_eq!(
            String::from_utf8(decompressed).expect("should be valid UTF-8"),
            "<html><body>hi world</body></html>",
            "should process the payload and drop trailing junk"
        );
    }

    #[test]
    fn test_gzip_to_none_produces_correct_output() {
        use flate2::write::GzEncoder;
        use std::io::Write as _;

        // Arrange
        let input_data = b"<html><body>hello world</body></html>";

        let mut compressed_input = Vec::new();
        {
            let mut enc = GzEncoder::new(&mut compressed_input, flate2::Compression::default());
            enc.write_all(input_data)
                .expect("should compress test input");
            enc.finish().expect("should finish compression");
        }

        let replacer = StreamingReplacer::new(vec![Replacement {
            find: "hello".to_owned(),
            replace_with: "hi".to_owned(),
        }]);

        let config = PipelineConfig {
            input_compression: Compression::Gzip,
            output_compression: Compression::None,
            chunk_size: 8192,
        };

        let mut pipeline = StreamingPipeline::new(config, replacer);
        let mut output = Vec::new();

        // Act
        pipeline
            .process(&*compressed_input, &mut output)
            .expect("should process gzip-to-none");

        // Assert
        let result = String::from_utf8(output).expect("should be valid UTF-8 uncompressed output");
        assert_eq!(
            result, "<html><body>hi world</body></html>",
            "should have replaced content after gzip decompression"
        );
    }

    #[test]
    fn test_brotli_round_trip_produces_valid_output() {
        use brotli::Decompressor;
        use brotli::enc::writer::CompressorWriter;
        use std::io::{Read as _, Write as _};

        let input_data = b"<html><body>hello world</body></html>";

        // Compress input with brotli
        let mut compressed_input = Vec::new();
        {
            let mut enc = CompressorWriter::new(&mut compressed_input, 4096, 4, 22);
            enc.write_all(input_data)
                .expect("should compress test input");
            enc.flush().expect("should flush brotli encoder");
        }

        let replacer = StreamingReplacer::new(vec![Replacement {
            find: "hello".to_owned(),
            replace_with: "hi".to_owned(),
        }]);

        let config = PipelineConfig {
            input_compression: Compression::Brotli,
            output_compression: Compression::Brotli,
            chunk_size: 8192,
        };

        let mut pipeline = StreamingPipeline::new(config, replacer);
        let mut output = Vec::new();

        pipeline
            .process(&*compressed_input, &mut output)
            .expect("should process brotli-to-brotli");

        // Decompress output and verify correctness
        let mut decompressed = Vec::new();
        Decompressor::new(&*output, 4096)
            .read_to_end(&mut decompressed)
            .expect("should decompress output \u{2014} implies encoder was finalized correctly");

        assert_eq!(
            String::from_utf8(decompressed).expect("should be valid UTF-8"),
            "<html><body>hi world</body></html>",
            "should have replaced content through brotli round-trip"
        );
    }

    #[test]
    fn test_html_rewriter_adapter_emits_output_per_chunk() {
        use lol_html::Settings;

        let settings = Settings::default();
        let mut adapter = HtmlRewriterAdapter::new(settings);

        // Send three chunks — lol_html may buffer internally, so individual
        // chunk outputs may vary by version. The contract is that concatenated
        // output is correct, and that output is not deferred entirely to is_last.
        let result1 = adapter
            .process_chunk(b"<html><body>", false)
            .expect("should process chunk1");
        let result2 = adapter
            .process_chunk(b"<p>hello</p>", false)
            .expect("should process chunk2");
        let result3 = adapter
            .process_chunk(b"</body></html>", true)
            .expect("should process final chunk");

        // At least one intermediate chunk should produce output (verifies
        // we're not deferring everything to is_last like the old adapter).
        assert!(
            !result1.is_empty() || !result2.is_empty(),
            "should emit some output before is_last"
        );

        // Concatenated output must be correct
        let mut all_output = result1;
        all_output.extend_from_slice(&result2);
        all_output.extend_from_slice(&result3);

        let output = String::from_utf8(all_output).expect("output should be valid UTF-8");
        assert!(
            output.contains("<html>"),
            "should contain html tag in concatenated output"
        );
        assert!(
            output.contains("<p>hello</p>"),
            "should contain paragraph in concatenated output"
        );
        assert!(
            output.contains("</html>"),
            "should contain closing html tag in concatenated output"
        );
    }

    #[test]
    fn test_streaming_pipeline_with_html_rewriter() {
        use lol_html::{Settings, element};

        let settings = Settings {
            element_content_handlers: vec![element!("a[href]", |el| {
                if let Some(href) = el.get_attribute("href")
                    && href.contains("example.com")
                {
                    el.set_attribute("href", &href.replace("example.com", "test.com"))?;
                }
                Ok(())
            })],
            ..Settings::default()
        };

        let adapter = HtmlRewriterAdapter::new(settings);
        let config = PipelineConfig::default();
        let mut pipeline = StreamingPipeline::new(config, adapter);

        let input = b"<html><body><a href=\"https://example.com\">Link</a></body></html>";
        let mut output = Vec::new();

        pipeline
            .process(&input[..], &mut output)
            .expect("pipeline should process HTML");

        let result = String::from_utf8(output).expect("output should be valid UTF-8");
        assert!(
            result.contains("https://test.com"),
            "Should have replaced URL"
        );
        assert!(
            !result.contains("example.com"),
            "Should not contain original URL"
        );
    }

    #[test]
    fn test_gzip_pipeline_with_html_rewriter() {
        use flate2::read::GzDecoder;
        use flate2::write::GzEncoder;
        use lol_html::{Settings, element};
        use std::io::{Read as _, Write as _};

        let settings = Settings {
            element_content_handlers: vec![element!("a[href]", |el| {
                if let Some(href) = el.get_attribute("href")
                    && href.contains("example.com")
                {
                    el.set_attribute("href", &href.replace("example.com", "test.com"))?;
                }
                Ok(())
            })],
            ..Settings::default()
        };

        let input = b"<html><body><a href=\"https://example.com\">Link</a></body></html>";

        let mut compressed_input = Vec::new();
        {
            let mut enc = GzEncoder::new(&mut compressed_input, flate2::Compression::default());
            enc.write_all(input).expect("should compress test input");
            enc.finish().expect("should finish compression");
        }

        let adapter = HtmlRewriterAdapter::new(settings);
        let config = PipelineConfig {
            input_compression: Compression::Gzip,
            output_compression: Compression::Gzip,
            chunk_size: 8192,
        };
        let mut pipeline = StreamingPipeline::new(config, adapter);
        let mut output = Vec::new();

        pipeline
            .process(&*compressed_input, &mut output)
            .expect("pipeline should process gzip HTML");

        let mut decompressed = Vec::new();
        GzDecoder::new(&*output)
            .read_to_end(&mut decompressed)
            .expect("should decompress output");

        let result = String::from_utf8(decompressed).expect("output should be valid UTF-8");
        assert!(
            result.contains("https://test.com"),
            "should have replaced URL through gzip HTML pipeline"
        );
        assert!(
            !result.contains("example.com"),
            "should not contain original URL after gzip HTML pipeline"
        );
    }
}

#[cfg(test)]
mod async_eof_contract_tests {
    use std::cell::Cell;
    use std::rc::Rc;
    use std::time::Duration;

    use futures::executor::block_on;
    use futures::future::LocalBoxFuture;
    use http::StatusCode;

    use super::*;
    use crate::platform::test_support::noop_services;
    use crate::streaming_processor::finish::{
        StreamFinish, StreamFinishDeadline, StreamFinishError, StreamFinishInput,
        StreamOutputWriter,
    };

    struct OptionalProcessor {
        calls: Rc<Cell<usize>>,
    }

    impl StreamProcessor for OptionalProcessor {
        fn process_chunk(&mut self, chunk: &[u8], _: bool) -> io::Result<Vec<u8>> {
            Ok(chunk.to_vec())
        }

        fn requires_async_finish(&self) -> bool {
            true
        }

        fn async_finish<'a>(
            &'a mut self,
            input: StreamFinishInput<'a>,
        ) -> Option<LocalBoxFuture<'a, Result<StreamFinish, Report<StreamFinishError>>>> {
            Some(Box::pin(async move {
                self.calls.set(self.calls.get() + 1);
                input.replacement.append(input.output)?;
                input.replacement.append(b"!")?;
                Ok(StreamFinish::Replace)
            }))
        }
    }

    struct ObservedReader(Rc<Cell<usize>>);

    impl Read for ObservedReader {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            self.0.set(self.0.get() + 1);
            Ok(0)
        }
    }

    #[test]
    fn async_eof_synchronous_pipeline_rejects_before_reading() {
        let reads = Rc::new(Cell::new(0));
        let calls = Rc::new(Cell::new(0));
        let mut pipeline = StreamingPipeline::new(
            PipelineConfig::default(),
            OptionalProcessor {
                calls: Rc::clone(&calls),
            },
        );
        let mut output = Vec::new();
        let error = pipeline
            .process(ObservedReader(Rc::clone(&reads)), &mut output)
            .expect_err("should reject an async-capable processor before input effects");
        assert!(
            format!("{error:?}").contains("async"),
            "should explain async requirement"
        );
        assert_eq!(reads.get(), 0, "should not consume the reader");
        assert_eq!(calls.get(), 0, "should not start the callback");
        assert!(output.is_empty(), "should not write output");
    }

    #[test]
    fn async_eof_callback_borrows_non_send_state_and_driver_output() {
        let calls = Rc::new(Cell::new(0));
        let mut processor = OptionalProcessor {
            calls: Rc::clone(&calls),
        };
        let services = noop_services();
        let deadline = StreamFinishDeadline::new(Duration::from_secs(1), false);
        let mut replacement = StreamOutputWriter::new(8);
        let outcome = block_on(
            processor
                .async_finish(StreamFinishInput {
                    response_status: StatusCode::OK,
                    output: b"tail",
                    replacement: &mut replacement,
                    services: &services,
                    deadline: &deadline,
                })
                .expect("should provide optional EOF work"),
        )
        .expect("should complete borrowed callback");
        assert_eq!(
            outcome,
            StreamFinish::Replace,
            "should accept the candidate"
        );
        assert_eq!(
            replacement.into_bytes(),
            b"tail!",
            "should append to un-emitted output"
        );
        assert_eq!(calls.get(), 1, "should call the finish once");
    }

    #[test]
    fn async_eof_ordinary_processor_creates_no_future() {
        let mut processor = StreamingReplacer::new(Vec::new());
        let services = noop_services();
        let deadline = StreamFinishDeadline::new(Duration::from_secs(1), false);
        let mut replacement = StreamOutputWriter::new(8);
        assert!(
            !processor.requires_async_finish(),
            "should default to synchronous processing"
        );
        assert!(
            processor
                .async_finish(StreamFinishInput {
                    response_status: StatusCode::OK,
                    output: b"tail",
                    replacement: &mut replacement,
                    services: &services,
                    deadline: &deadline,
                })
                .is_none(),
            "should create no future by default"
        );
    }
}
