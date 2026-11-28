//! Bootstrap, session handshake, and packet framing used by `vsocktun`.
//!
//! The tunnel transport itself is stream-oriented, so this module provides the
//! three pieces of structure the relay needs on top of raw bytes:
//! - a small bootstrap exchange that lets the parent tell the enclave which TUN
//!   CIDR, queue count, MTU, and resolver file to install locally
//! - a small session header that lets both sides assemble shard streams into one
//!   logical tunnel session and agree on the framing mode
//! - length-prefixed packet framing so TUN payloads can be forwarded without
//!   depending on any stream-level message boundaries

use bytemuck::{Pod, Zeroable};
use ciborium::{de::from_reader, ser::into_writer};
use std::future::poll_fn;
use std::io;
use std::io::Cursor;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const HELLO_MAGIC: [u8; 8] = *b"VSTUN002";
const HELLO_CAP_RAW_TUN_FRAMES: u32 = 1;
const BOOTSTRAP_REQUEST_MAGIC: [u8; 8] = *b"VSTCFG01";
const BOOTSTRAP_RESPONSE_MAGIC: [u8; 8] = *b"VSTCFG02";
const MAX_BOOTSTRAP_RESPONSE_PAYLOAD_BYTES: usize = u16::MAX as usize;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct HelloWire {
    magic: [u8; 8],
    session_id: [u8; 8],
    queues: [u8; 2],
    shard: [u8; 2],
    capabilities: [u8; 4],
}

const BOOTSTRAP_REQUEST_RESERVED_BYTES: usize =
    std::mem::size_of::<HelloWire>() - BOOTSTRAP_REQUEST_MAGIC.len();

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct BootstrapRequestWire {
    magic: [u8; 8],
    reserved: [u8; BOOTSTRAP_REQUEST_RESERVED_BYTES],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct BootstrapResponseHeader {
    magic: [u8; 8],
    payload_len: [u8; 2],
}

fn check_magic(bytes: &[u8], expected: &[u8], error: &'static str) -> io::Result<()> {
    if bytes.get(..expected.len()) == Some(expected) {
        Ok(())
    } else {
        Err(io::Error::new(io::ErrorKind::InvalidData, error))
    }
}

/// First message accepted on a newly connected VSOCK stream.
///
/// The parent uses this to distinguish one-off enclave bootstrap requests from
/// normal shard handshakes on the shared listener port.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum InitialRequest {
    Bootstrap(BootstrapRequest),
    Hello(Hello),
}

impl InitialRequest {
    /// Reads one fixed-width initial request from a newly connected stream.
    pub(crate) async fn read_from_async<R: AsyncRead + Unpin>(reader: &mut R) -> io::Result<Self> {
        let mut bytes = [0_u8; Hello::ENCODED_LEN];
        reader.read_exact(&mut bytes).await?;

        if bytes[..BOOTSTRAP_REQUEST_MAGIC.len()] == BOOTSTRAP_REQUEST_MAGIC {
            Ok(Self::Bootstrap(BootstrapRequest::decode(bytes)?))
        } else if bytes[..HELLO_MAGIC.len()] == HELLO_MAGIC {
            Ok(Self::Hello(Hello::decode(bytes)?))
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "received unrecognized vsocktun initial request magic",
            ))
        }
    }
}

/// Fixed-width request sent by the enclave before it creates its TUN device.
///
/// The parent answers with the effective tunnel configuration and the
/// `resolv.conf` contents the enclave should install locally.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BootstrapRequest;

impl BootstrapRequest {
    /// Builds the bootstrap request sent before enclave-side TUN setup.
    pub(crate) fn new() -> Self {
        Self
    }

    /// Encodes the request into the exact on-the-wire byte layout.
    pub(crate) fn encode(self) -> [u8; Hello::ENCODED_LEN] {
        bytemuck::cast(BootstrapRequestWire {
            magic: BOOTSTRAP_REQUEST_MAGIC,
            reserved: [0_u8; BOOTSTRAP_REQUEST_RESERVED_BYTES],
        })
    }

    fn decode(bytes: [u8; Hello::ENCODED_LEN]) -> io::Result<Self> {
        let wire = bytemuck::cast::<_, BootstrapRequestWire>(bytes);
        check_magic(
            &wire.magic,
            &BOOTSTRAP_REQUEST_MAGIC,
            "received invalid vsocktun bootstrap request magic",
        )?;

        Ok(Self)
    }

    /// Writes the fixed-width bootstrap request to an asynchronous byte stream.
    pub(crate) async fn write_to_async<W: AsyncWrite + Unpin>(
        self,
        writer: &mut W,
    ) -> io::Result<()> {
        writer.write_all(&self.encode()).await
    }
}

/// Parent-provided enclave bootstrap data returned before the tunnel session is
/// assembled.
///
/// The response carries the enclave-side TUN address, the parent gateway
/// address, the negotiated shard count, optional MTU override, and the exact
/// `resolv.conf` contents the enclave should install. The outer message keeps a
/// fixed magic and payload length, while the body itself is CBOR.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BootstrapResponse {
    /// Parent-side TUN address with prefix, used as the enclave's default
    /// gateway.
    pub(crate) parent_tun_address: String,
    /// Enclave-side TUN address with prefix, used to create the local TUN.
    pub(crate) enclave_tun_address: String,
    /// Shard count chosen by the parent for this tunnel deployment.
    pub(crate) queues: u16,
    /// Optional MTU override propagated from the parent-side deployment.
    pub(crate) mtu: Option<u32>,
    /// Rewritten `resolv.conf` contents that point DNS at the parent tunnel IP.
    pub(crate) resolv_conf: Vec<u8>,
}

impl BootstrapResponse {
    const HEADER_LEN: usize = std::mem::size_of::<BootstrapResponseHeader>();

    /// Reads a bootstrap response from an asynchronous byte stream.
    pub(crate) async fn read_from_async<R: AsyncRead + Unpin>(reader: &mut R) -> io::Result<Self> {
        let mut header = [0_u8; Self::HEADER_LEN];
        reader.read_exact(&mut header).await?;

        let header = bytemuck::cast::<_, BootstrapResponseHeader>(header);

        check_magic(
            &header.magic,
            &BOOTSTRAP_RESPONSE_MAGIC,
            "received invalid vsocktun bootstrap response magic",
        )?;

        let payload_len = usize::from(u16::from_be_bytes(header.payload_len));
        let mut payload = vec![0_u8; payload_len];
        reader.read_exact(&mut payload).await?;
        let mut payload_reader = Cursor::new(payload.as_slice());
        let (parent_tun_address, enclave_tun_address, queues, mtu, resolv_conf): (
            String,
            String,
            u16,
            Option<u32>,
            Vec<u8>,
        ) = from_reader(&mut payload_reader).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("failed to decode vsocktun bootstrap response body: {err}"),
            )
        })?;
        if payload_reader.position() as usize != payload.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "received trailing bytes after vsocktun bootstrap response body",
            ));
        }

        if queues == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "received vsocktun bootstrap response with zero queues",
            ));
        }
        if parent_tun_address.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "received empty vsocktun bootstrap parent address",
            ));
        }
        if enclave_tun_address.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "received empty vsocktun bootstrap enclave address",
            ));
        }

        Ok(Self {
            parent_tun_address,
            enclave_tun_address,
            queues,
            mtu,
            resolv_conf,
        })
    }

    /// Writes the bootstrap response to an asynchronous byte stream.
    pub(crate) async fn write_to_async<W: AsyncWrite + Unpin>(
        &self,
        writer: &mut W,
    ) -> io::Result<()> {
        if self.queues == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "bootstrap response queue count must be at least one",
            ));
        }

        let body = (
            self.parent_tun_address.as_str(),
            self.enclave_tun_address.as_str(),
            self.queues,
            self.mtu,
            self.resolv_conf.as_slice(),
        );
        let mut payload = Vec::new();
        into_writer(&body, &mut payload).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("failed to encode vsocktun bootstrap response body: {err}"),
            )
        })?;
        let payload_len = u16::try_from(payload.len()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "bootstrap response body exceeds maximum encoded length of {MAX_BOOTSTRAP_RESPONSE_PAYLOAD_BYTES} bytes"
                ),
            )
        })?;

        let header: [u8; Self::HEADER_LEN] = bytemuck::cast(BootstrapResponseHeader {
            magic: BOOTSTRAP_RESPONSE_MAGIC,
            payload_len: payload_len.to_be_bytes(),
        });

        writer.write_all(&header).await?;
        writer.write_all(&payload).await
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Handshake header sent once on each shard stream before packet forwarding.
///
/// Every shard in one logical session carries the same `session_id` and queue
/// count, but a distinct `shard` index. That lets the parent assemble several
/// independently accepted VSOCK streams back into one tunnel session.
pub(crate) struct Hello {
    /// Logical session identifier shared by every shard in one reconnect attempt.
    pub(crate) session_id: u64,
    /// Total shard count the sender expects the peer to assemble.
    pub(crate) queues: u16,
    /// Zero-based index of this shard inside the logical session.
    pub(crate) shard: u16,
    capabilities: u32,
}

impl Hello {
    /// Number of bytes in the fixed-width handshake header.
    pub(crate) const ENCODED_LEN: usize = std::mem::size_of::<HelloWire>();

    /// Builds the handshake header for one shard connection.
    pub(crate) fn new(session_id: u64, queues: u16, shard: u16, raw_tun_frames: bool) -> Self {
        Self {
            session_id,
            queues,
            shard,
            capabilities: if raw_tun_frames {
                HELLO_CAP_RAW_TUN_FRAMES
            } else {
                0
            },
        }
    }

    /// Reports whether the sender expects framed payloads to contain raw TUN
    /// frames, including virtio-net headers.
    pub(crate) fn supports_raw_tun_frames(self) -> bool {
        self.capabilities & HELLO_CAP_RAW_TUN_FRAMES != 0
    }

    /// Encodes the handshake into the exact on-the-wire byte layout.
    pub(crate) fn encode(self) -> [u8; Self::ENCODED_LEN] {
        bytemuck::cast(HelloWire {
            magic: HELLO_MAGIC,
            session_id: self.session_id.to_be_bytes(),
            queues: self.queues.to_be_bytes(),
            shard: self.shard.to_be_bytes(),
            capabilities: self.capabilities.to_be_bytes(),
        })
    }

    fn decode(bytes: [u8; Self::ENCODED_LEN]) -> io::Result<Self> {
        let wire = bytemuck::cast::<_, HelloWire>(bytes);
        check_magic(
            &wire.magic,
            &HELLO_MAGIC,
            "received invalid vsocktun session header magic",
        )?;

        Ok(Self {
            session_id: u64::from_be_bytes(wire.session_id),
            queues: u16::from_be_bytes(wire.queues),
            shard: u16::from_be_bytes(wire.shard),
            capabilities: u32::from_be_bytes(wire.capabilities),
        })
    }

    /// Writes the fixed-width handshake to an asynchronous byte stream.
    pub(crate) async fn write_to_async<W: AsyncWrite + Unpin>(
        self,
        writer: &mut W,
    ) -> io::Result<()> {
        writer.write_all(&self.encode()).await
    }
}

/// Smallest size of the receive buffer of a [`FrameReader`], in bytes. One read from the socket
/// can return as much as the buffer has room for, so a buffer of this size takes several small
/// frames, or the parts of a large one, with one read.
const MIN_RECEIVE_BUFFER_BYTES: usize = 256 * 1024;

/// Decoder for framed TUN payloads read from a VSOCK byte stream.
///
/// It reads from the socket into one buffer, as much as the socket has, and hands out the
/// frames in place. So one read can serve the header and the payload of a frame, and several
/// small frames. A frame that is not complete stays in the buffer until the next read.
#[derive(Debug)]
pub(crate) struct FrameReader {
    max_payload_bytes: usize,
    /// The bytes from the socket. `buffer[start..end]` is not yet handed out.
    buffer: Box<[u8]>,
    start: usize,
    end: usize,
    /// Payload length of the frame that [`FrameReader::current_payload`] returns, when a frame
    /// is ready.
    ready_payload_len: Option<usize>,
    /// Whether the reader counts its reads and notes for each frame if it was there without a
    /// wait. Only the packet counters use the results.
    observe_reads: bool,
    /// Whether the first bytes of the current frame were there without a wait: bytes of it were
    /// in the buffer when the reader started on it, or the first read for it was ready at its
    /// first poll. `None` before that is known, and when `observe_reads` is off.
    first_read_ready: Option<bool>,
    /// Reads from the socket that returned bytes, since the previous
    /// [`FrameReader::take_reads`]. Stays 0 when `observe_reads` is off.
    reads: u64,
}

impl FrameReader {
    /// Prepares a reader that rejects frames larger than one local TUN packet    /// and buffer. With `observe_reads` it counts its reads and notes for each frame whether it was there without a
    /// wait. See [`FrameReader::take_reads`] and [`FrameReader::take_first_read_ready`].
    pub(crate) fn new(max_payload_bytes: usize, observe_reads: bool) -> Self {
        // The buffer must hold the largest frame.
        let buffer_bytes = MIN_RECEIVE_BUFFER_BYTES.max(FRAME_HEADER_BYTES + max_payload_bytes);
        Self {
            max_payload_bytes,
            buffer: vec![0_u8; buffer_bytes].into_boxed_slice(),
            start: 0,
            end: 0,
            ready_payload_len: None,
            observe_reads,
            first_read_ready: None,
            reads: 0,
        }
    }

    /// Returns whether the first bytes of the current frame were there without a wait: bytes of
    /// it were in the buffer when the reader started on it, or the first read for it was ready
    /// at its first poll. Returns `false` when the reader does not observe its reads. Call it
    /// once for each frame, before [`FrameReader::finish_frame`].
    pub(crate) fn take_first_read_ready(&mut self) -> bool {
        self.first_read_ready.take().unwrap_or(false)
    }

    /// Returns the number of reads from the socket that returned bytes since the previous
    /// call. One read can serve several frames, so the value is 0 for a frame that was already
    /// in the buffer. Returns 0 when the reader does not observe its reads.
    pub(crate) fn take_reads(&mut self) -> u64 {
        std::mem::take(&mut self.reads)
    }

    /// Borrows the payload from the most recently completed frame.
    ///
    /// The borrow stays valid until [`FrameReader::finish_frame`] starts the
    /// next packet.
    ///
    /// Panics when no frame is ready, which is a bug of the caller:
    /// [`FrameReader::read_frame_async`] must have returned a length since the previous
    /// [`FrameReader::finish_frame`].
    pub(crate) fn current_payload(&self) -> &[u8] {
        let payload_len = self
            .ready_payload_len
            .expect("current_payload requires a completed frame");
        let payload_start = self.start + FRAME_HEADER_BYTES;
        &self.buffer[payload_start..payload_start + payload_len]
    }

    /// Marks the current frame as consumed. The bytes after it stay in the buffer for the
    /// next frame.
    pub(crate) fn finish_frame(&mut self) {
        if let Some(payload_len) = self.ready_payload_len.take() {
            self.start += FRAME_HEADER_BYTES + payload_len;
            if self.start == self.end {
                // Nothing is left: the next read starts at the front of the buffer.
                self.start = 0;
                self.end = 0;
            }
        }
        if self.observe_reads {
            self.first_read_ready = None;
        }
    }

    /// Returns the payload length that the header at the front of the buffered bytes names, or
    /// `None` when the header is not complete yet.
    fn buffered_payload_len(&self) -> io::Result<Option<usize>> {
        let Some(header) = self.buffer[self.start..self.end].first_chunk::<FRAME_HEADER_BYTES>()
        else {
            return Ok(None);
        };
        let payload_len = u32::from_be_bytes(*header) as usize;
        if payload_len == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "received empty framed packet",
            ));
        }
        if payload_len > self.max_payload_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "received framed packet larger than configured maximum of {} bytes",
                    self.max_payload_bytes
                ),
            ));
        }
        Ok(Some(payload_len))
    }

    /// Returns the payload length of the frame at the front of the buffered bytes when the
    /// whole frame is there.
    fn buffered_frame(&self) -> io::Result<Option<usize>> {
        Ok(self
            .buffered_payload_len()?
            .filter(|payload_len| self.end - self.start >= FRAME_HEADER_BYTES + payload_len))
    }

    /// Moves the buffered bytes to the front of the buffer when the frame that they start does
    /// not fit behind them. The bytes are a part of one frame, so this copies less than one
    /// frame. When the reader keeps up with the socket the buffer runs empty between reads,
    /// [`FrameReader::finish_frame`] starts again at the front, and nothing is copied.
    fn make_room(&mut self, payload_len: Option<usize>) {
        // Without a complete header the frame can have any size up to the maximum.
        let frame_bytes = FRAME_HEADER_BYTES + payload_len.unwrap_or(self.max_payload_bytes);
        if self.start > 0 && self.buffer.len() - self.start < frame_bytes {
            self.buffer.copy_within(self.start..self.end, 0);
            self.end -= self.start;
            self.start = 0;
        }
    }

    /// Advances decoding with at most one read from the socket, which takes as many bytes as
    /// are available and fit in the buffer.
    ///
    /// Returns `Ok(None)` while the frame is still incomplete and `Ok(Some(len))`
    /// once a full packet payload is ready in [`FrameReader::current_payload`]. It does not
    /// read when the buffer already holds a whole frame.
    pub(crate) async fn read_frame_async<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
    ) -> io::Result<Option<usize>> {
        if let Some(payload_len) = self.buffered_frame()? {
            if self.observe_reads {
                self.first_read_ready.get_or_insert(true);
            }
            self.ready_payload_len = Some(payload_len);
            return Ok(Some(payload_len));
        }

        if self.observe_reads && self.start < self.end {
            // Bytes of this frame are in the buffer already, so its first bytes did not wait
            // for the caller. An earlier answer for the same frame stays.
            self.first_read_ready.get_or_insert(true);
        }
        let payload_len = self.buffered_payload_len()?;
        self.make_room(payload_len);
        let free = &mut self.buffer[self.end..];
        let read = if self.observe_reads && self.first_read_ready.is_none() {
            // The first read for this frame. The reader notes at the first poll whether the
            // read was ready, and keeps the answer. So the answer survives when the caller
            // drops this future and calls again.
            let first_read_ready = &mut self.first_read_ready;
            let mut read = std::pin::pin!(reader.read(free));
            poll_fn(|context| {
                let poll = read.as_mut().poll(context);
                first_read_ready.get_or_insert(poll.is_ready());
                poll
            })
            .await?
        } else {
            reader.read(free).await?
        };
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                if payload_len.is_some() {
                    "vsock shard closed while reading packet payload"
                } else {
                    "vsock shard closed while reading packet header"
                },
            ));
        }
        self.end += read;
        if self.observe_reads {
            self.reads += 1;
        }

        self.ready_payload_len = self.buffered_frame()?;
        Ok(self.ready_payload_len)
    }
}

/// Number of bytes of the big-endian payload length that precedes each packet
/// on a VSOCK shard.
pub(crate) const FRAME_HEADER_BYTES: usize = 4;

/// Best-effort writer for a borrowed slice: a packet for the TUN queue, or a
/// frame for a VSOCK shard.
///
/// This keeps partial-write bookkeeping separate from the higher-level shard
/// control flow without copying the payload into a new owned buffer.
#[derive(Debug)]
pub(crate) struct PendingSliceWrite<'a> {
    bytes: &'a [u8],
    written: usize,
}

impl<'a> PendingSliceWrite<'a> {
    /// Tracks a borrowed packet while repeated writes drain it into the TUN
    /// queue.
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, written: 0 }
    }

    /// Prepares a packet for length-prefixed transmission on a VSOCK shard.
    ///
    /// `frame` holds [`FRAME_HEADER_BYTES`] of spare room followed by the
    /// packet. The length goes into the spare room, so that header and packet
    /// are one buffer and leave with one write.
    pub(crate) fn framed(frame: &'a mut [u8]) -> io::Result<Self> {
        let Some((header, payload)) = frame.split_first_chunk_mut::<FRAME_HEADER_BYTES>() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "frame buffer has no room for the length header",
            ));
        };
        let payload_len = u32::try_from(payload.len()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "packet exceeds maximum framed size of 4294967295 bytes",
            )
        })?;
        *header = payload_len.to_be_bytes();

        Ok(Self::new(frame))
    }

    /// Returns the whole slice, written or not.
    pub(crate) fn bytes(&self) -> &'a [u8] {
        self.bytes
    }

    /// Returns the suffix that still needs to be written.
    pub(crate) fn remaining(&self) -> &[u8] {
        &self.bytes[self.written..]
    }

    /// Records one successful write and reports whether the whole slice is now
    /// complete.
    pub(crate) fn advance(&mut self, written: usize) -> bool {
        self.written += written;
        self.written == self.bytes.len()
    }

    /// Writes as much of the slice as the underlying stream currently accepts
    /// and reports whether the whole slice is complete.
    pub(crate) async fn write_to_async<W: AsyncWrite + Unpin>(
        &mut self,
        writer: &mut W,
    ) -> io::Result<bool> {
        match writer.write(self.remaining()).await? {
            0 => Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "failed to make forward progress while writing packet",
            )),
            written => Ok(self.advance(written)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BootstrapRequest, BootstrapResponse, FrameReader, Hello, InitialRequest,
        MAX_BOOTSTRAP_RESPONSE_PAYLOAD_BYTES, PendingSliceWrite,
    };
    use ciborium::ser::into_writer;
    use std::fs::File;
    use std::io::{self, Read, Seek, SeekFrom, Write};
    use tempfile::tempfile;
    use tokio::io::{self as tokio_io, AsyncWriteExt};
    use tokio::runtime::Builder;

    struct LimitedWriter {
        chunk_size: usize,
        bytes: Vec<u8>,
    }

    impl LimitedWriter {
        fn new(chunk_size: usize) -> Self {
            Self {
                chunk_size,
                bytes: Vec::new(),
            }
        }
    }

    impl Write for LimitedWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let written = buf.len().min(self.chunk_size);
            self.bytes.extend_from_slice(&buf[..written]);
            Ok(written)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn reset_file(file: &mut File) -> io::Result<()> {
        file.seek(SeekFrom::Start(0))?;
        Ok(())
    }

    fn test_runtime() -> tokio::runtime::Runtime {
        Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime should be created")
    }

    fn read_hello<R: Read>(reader: &mut R) -> io::Result<Hello> {
        let mut bytes = [0_u8; Hello::ENCODED_LEN];
        reader.read_exact(&mut bytes)?;

        Hello::decode(bytes)
    }

    fn bootstrap_response_with_resolv_conf_len(resolv_conf_len: usize) -> BootstrapResponse {
        BootstrapResponse {
            parent_tun_address: "10.118.0.1/24".to_owned(),
            enclave_tun_address: "10.118.0.2/24".to_owned(),
            queues: 8,
            mtu: Some(1400),
            resolv_conf: vec![b'x'; resolv_conf_len],
        }
    }

    fn bootstrap_response_payload_len(response: &BootstrapResponse) -> usize {
        let body = (
            response.parent_tun_address.as_str(),
            response.enclave_tun_address.as_str(),
            response.queues,
            response.mtu,
            response.resolv_conf.as_slice(),
        );
        let mut payload = Vec::new();
        into_writer(&body, &mut payload).expect("bootstrap response body should encode");
        payload.len()
    }

    fn max_fitting_bootstrap_resolv_conf_len() -> usize {
        let mut best = 0;
        let mut low = 0;
        let mut high = MAX_BOOTSTRAP_RESPONSE_PAYLOAD_BYTES;

        while low <= high {
            let mid = low + (high - low) / 2;
            let response = bootstrap_response_with_resolv_conf_len(mid);
            if bootstrap_response_payload_len(&response) <= MAX_BOOTSTRAP_RESPONSE_PAYLOAD_BYTES {
                best = mid;
                low = mid + 1;
            } else {
                high = mid.saturating_sub(1);
            }
        }

        best
    }

    /// Decodes the next frame from `input` and returns a copy of its payload.
    fn read_frame(reader: &mut FrameReader, input: &mut &[u8]) -> io::Result<Vec<u8>> {
        test_runtime().block_on(async {
            loop {
                if reader.read_frame_async(input).await?.is_some() {
                    let payload = reader.current_payload().to_vec();
                    reader.finish_frame();
                    return Ok(payload);
                }
            }
        })
    }

    /// Returns the bytes of one frame with `payload`.
    fn frame_bytes(payload: &[u8]) -> Vec<u8> {
        let mut frame = vec![0_u8; super::FRAME_HEADER_BYTES];
        frame.extend_from_slice(payload);
        let mut written = Vec::new();
        let mut pending =
            PendingSliceWrite::framed(&mut frame).expect("packet should fit into framed payload");
        while !write_pending_slice(&mut pending, &mut written).expect("frame should write") {}
        written
    }

    fn write_pending_slice<W: Write>(
        pending: &mut PendingSliceWrite<'_>,
        writer: &mut W,
    ) -> io::Result<bool> {
        match writer.write(pending.remaining()) {
            Ok(0) => Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "failed to make forward progress while writing packet",
            )),
            Ok(written) => Ok(pending.advance(written)),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => Ok(false),
            Err(err) => Err(err),
        }
    }

    #[test]
    fn hello_round_trip() {
        // This locks down the handshake wire format so both tunnel endpoints keep
        // agreeing on session metadata and capability bits.
        let hello = Hello::new(42, 8, 3, true);

        let encoded = hello.encode();
        assert_eq!(
            encoded,
            [
                b'V', b'S', b'T', b'U', b'N', b'0', b'0', b'2', 0, 0, 0, 0, 0, 0, 0, 42, 0, 8, 0,
                3, 0, 0, 0, 1,
            ]
        );
        let mut file = tempfile().expect("temporary file should be created");
        file.write_all(&encoded)
            .expect("hello bytes should be written to temporary file");
        reset_file(&mut file).expect("temporary file should rewind");

        let decoded = read_hello(&mut file).expect("hello bytes should decode");
        assert_eq!(decoded, hello);
        assert!(decoded.supports_raw_tun_frames());
    }

    #[test]
    fn bootstrap_request_is_distinct_from_hello() {
        // The parent listener multiplexes bootstrap and shard traffic on one
        // port, so the first fixed-width message must distinguish them.
        test_runtime().block_on(async {
            let (mut writer, mut reader) = tokio_io::duplex(Hello::ENCODED_LEN);
            BootstrapRequest::new()
                .write_to_async(&mut writer)
                .await
                .expect("bootstrap request should write");

            let request = InitialRequest::read_from_async(&mut reader)
                .await
                .expect("bootstrap request should decode");
            assert_eq!(request, InitialRequest::Bootstrap(BootstrapRequest::new()));
        });
    }

    #[test]
    fn bootstrap_response_round_trip() {
        // The enclave now learns its tunnel CIDR, queue count, and resolver
        // contents from the parent before it creates the TUN device.
        test_runtime().block_on(async {
            let (mut writer, mut reader) = tokio_io::duplex(4096);
            let expected = BootstrapResponse {
                resolv_conf: b"search svc.cluster.local\nnameserver 10.118.0.1\n".to_vec(),
                ..bootstrap_response_with_resolv_conf_len(0)
            };
            expected
                .write_to_async(&mut writer)
                .await
                .expect("bootstrap response should write");

            let decoded = BootstrapResponse::read_from_async(&mut reader)
                .await
                .expect("bootstrap response should decode");
            assert_eq!(decoded, expected);
        });
    }

    #[test]
    fn bootstrap_response_allows_largest_encoded_body_that_fits_u16() {
        // The bootstrap body is now capped to 16 bits, so the largest encodable
        // resolver payload must still round-trip without truncation.
        test_runtime().block_on(async {
            let max_resolv_conf_len = max_fitting_bootstrap_resolv_conf_len();
            let response = bootstrap_response_with_resolv_conf_len(max_resolv_conf_len);
            assert!(
                bootstrap_response_payload_len(&response) <= MAX_BOOTSTRAP_RESPONSE_PAYLOAD_BYTES
            );
            assert!(
                bootstrap_response_payload_len(&bootstrap_response_with_resolv_conf_len(
                    max_resolv_conf_len + 1,
                )) > MAX_BOOTSTRAP_RESPONSE_PAYLOAD_BYTES
            );

            let (mut writer, mut reader) = tokio_io::duplex(
                BootstrapResponse::HEADER_LEN + MAX_BOOTSTRAP_RESPONSE_PAYLOAD_BYTES,
            );
            response
                .write_to_async(&mut writer)
                .await
                .expect("maximum bootstrap response should write");

            let decoded = BootstrapResponse::read_from_async(&mut reader)
                .await
                .expect("maximum bootstrap response should decode");
            assert_eq!(decoded, response);
        });
    }

    #[test]
    fn bootstrap_response_rejects_encoded_body_larger_than_u16() {
        // Oversized bootstrap payloads should fail before any bytes are put on
        // the wire, because mixed-version fallback is intentionally unsupported.
        test_runtime().block_on(async {
            let response = bootstrap_response_with_resolv_conf_len(
                max_fitting_bootstrap_resolv_conf_len() + 1,
            );
            let (mut writer, _reader) = tokio_io::duplex(1);
            let err = response
                .write_to_async(&mut writer)
                .await
                .expect_err("oversized bootstrap response should be rejected");

            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
            assert!(err.to_string().contains("65535 bytes"));
        });
    }

    #[test]
    fn framed_packet_round_trip() {
        // This proves the length-prefix framing preserves payload boundaries when
        // packets move between stream-oriented VSOCK and packet-oriented TUN.
        let packet = vec![1_u8, 2, 3, 4, 5];
        let stream = frame_bytes(&packet);
        assert_eq!(stream, [0, 0, 0, 5, 1, 2, 3, 4, 5]);

        let mut reader = FrameReader::new(4096, false);
        let decoded = read_frame(&mut reader, &mut stream.as_slice())
            .expect("reader should decode the packet");
        assert_eq!(decoded, packet);
    }

    #[test]
    fn one_read_serves_all_frames_that_wait() {
        // 100 small frames wait in the socket. A reader that asks for the header and the
        // payload of each frame alone needs 200 reads for them.
        let mut stream = Vec::new();
        for index in 0..100_u8 {
            stream.extend_from_slice(&frame_bytes(&[index; 64]));
        }
        let mut input = stream.as_slice();
        let mut reader = FrameReader::new(4096, true);
        let mut reads = 0;
        for index in 0..100_u8 {
            let decoded = read_frame_counted(&mut reader, &mut input, &mut reads)
                .expect("reader should decode each frame");
            assert_eq!(decoded.0, vec![index; 64]);
            // The first frame needs the read. The others are in the buffer already, so they
            // are there without a wait.
            if index > 0 {
                assert!(decoded.1, "frame {index}");
            }
        }
        assert_eq!(reads, 1);
        assert!(input.is_empty());
    }

    /// Like [`read_frame`], and adds the reads of the frame to `reads`. Also returns whether
    /// the frame was there without a wait.
    fn read_frame_counted(
        reader: &mut FrameReader,
        input: &mut &[u8],
        reads: &mut u64,
    ) -> io::Result<(Vec<u8>, bool)> {
        test_runtime().block_on(async {
            loop {
                if reader.read_frame_async(input).await?.is_some() {
                    let payload = reader.current_payload().to_vec();
                    let ready = reader.take_first_read_ready();
                    *reads += reader.take_reads();
                    reader.finish_frame();
                    return Ok((payload, ready));
                }
            }
        })
    }

    /// Gives out its bytes in pieces of at most `chunk_size` for each read.
    struct ChunkedReader<'a> {
        bytes: &'a [u8],
        chunk_size: usize,
    }

    impl tokio::io::AsyncRead for ChunkedReader<'_> {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _context: &mut std::task::Context<'_>,
            buffer: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            let count = self
                .chunk_size
                .min(self.bytes.len())
                .min(buffer.remaining());
            let (now, later) = self.bytes.split_at(count);
            buffer.put_slice(now);
            self.bytes = later;
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[test]
    fn a_frame_whose_header_came_with_an_earlier_read_counts_as_ready() {
        test_runtime().block_on(async {
            let (mut writer, mut socket) = tokio_io::duplex(256);
            let mut reader = FrameReader::new(4096, true);
            // One read returns all of frame A and the header of frame B.
            writer
                .write_all(&[0, 0, 0, 2, 1, 2, 0, 0, 0, 3])
                .await
                .expect("first part should write");
            assert_eq!(
                reader.read_frame_async(&mut socket).await.expect("frame A"),
                Some(2)
            );
            assert_eq!(reader.current_payload(), [1, 2]);
            reader.finish_frame();

            // The payload of B arrives later, so the read for it has to wait.
            let write_later = async {
                tokio::time::sleep(tokio::time::Duration::from_millis(20)).await;
                writer
                    .write_all(&[7, 8, 9])
                    .await
                    .expect("payload should write");
            };
            let read = async {
                loop {
                    if reader
                        .read_frame_async(&mut socket)
                        .await
                        .expect("frame B")
                        .is_some()
                    {
                        break;
                    }
                }
            };
            tokio::join!(write_later, read);
            assert_eq!(reader.current_payload(), [7, 8, 9]);
            // The first bytes of B were in the buffer before the reader asked for B.
            assert!(reader.take_first_read_ready());
        });
    }

    #[test]
    fn frames_survive_any_split_of_the_stream_into_reads() {
        // Frames of several sizes, the largest as large as the reader accepts. The stream
        // arrives in pieces whose size has no relation to the frames, so headers and payloads
        // are cut at every possible place, and the buffer has to move a partial frame to its
        // front many times.
        let max_payload = 5_000;
        let payloads: Vec<Vec<u8>> = (0..400_usize)
            .map(|index| vec![(index % 251) as u8; [1, 3, 64, 1_448, max_payload][index % 5]])
            .collect();
        let stream: Vec<u8> = payloads
            .iter()
            .flat_map(|payload| frame_bytes(payload))
            .collect();

        for chunk_size in [1, 2, 3, 5, 7, 1_000, 4_999, 70_000] {
            // A buffer of the smallest size that the reader allows, to force the moves.
            let mut reader = FrameReader::new(max_payload, false);
            reader.buffer = vec![0_u8; super::FRAME_HEADER_BYTES + max_payload].into_boxed_slice();
            let mut input = ChunkedReader {
                bytes: &stream,
                chunk_size,
            };
            test_runtime().block_on(async {
                for (index, payload) in payloads.iter().enumerate() {
                    loop {
                        let frame = reader
                            .read_frame_async(&mut input)
                            .await
                            .expect("reader should decode each frame");
                        if frame.is_some() {
                            break;
                        }
                    }
                    assert_eq!(
                        reader.current_payload(),
                        payload.as_slice(),
                        "frame {index} with reads of {chunk_size} bytes"
                    );
                    reader.finish_frame();
                }
            });
            assert!(input.bytes.is_empty());
        }
    }

    #[test]
    fn frame_reader_rejects_bad_lengths_and_a_closed_stream() {
        let read = |stream: &[u8]| read_frame(&mut FrameReader::new(16, false), &mut &*stream);
        // A frame without payload.
        let err = read(&[0, 0, 0, 0]).expect_err("an empty frame should be rejected");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        // A payload that is larger than the reader accepts.
        let err = read(&[0, 0, 0, 17]).expect_err("a frame that is too large should be rejected");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        // The stream ends inside the header, and inside the payload.
        let err = read(&[0, 0]).expect_err("a cut header should be an error");
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        assert!(err.to_string().contains("header"), "{err}");
        let err = read(&[0, 0, 0, 4, 1, 2]).expect_err("a cut payload should be an error");
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        assert!(err.to_string().contains("payload"), "{err}");
    }

    #[test]
    fn pending_slice_write_handles_partial_writes() {
        // TUN writes may accept only part of a packet, so this verifies the
        // resumable write helper does not lose or duplicate bytes.
        let packet = [1_u8, 2, 3, 4, 5];
        let mut writer = LimitedWriter::new(2);
        let mut pending = PendingSliceWrite::new(&packet);

        while !write_pending_slice(&mut pending, &mut writer)
            .expect("partial writes should make progress")
        {}

        assert_eq!(writer.bytes, packet);
    }

    #[test]
    fn pending_framed_write_handles_partial_writes() {
        // VSOCK writes can also stop mid-header or mid-payload; this keeps the
        // framed writer honest across those boundaries.
        let mut frame = [0_u8, 0, 0, 0, 1, 2, 3, 4, 5];
        let mut writer = LimitedWriter::new(2);
        let mut pending =
            PendingSliceWrite::framed(&mut frame).expect("packet should fit into framed payload");

        while !write_pending_slice(&mut pending, &mut writer)
            .expect("partial writes should make progress")
        {}

        assert_eq!(writer.bytes, [0, 0, 0, 5, 1, 2, 3, 4, 5]);
    }

    #[test]
    fn async_frame_reader_grows_buffer_after_smaller_frame() {
        // Sessions carry differently sized packets back-to-back, so this checks
        // that one small frame does not prevent the next larger frame from being
        // read on the same shard.
        test_runtime().block_on(async {
            let small_packet = [1_u8, 2, 3, 4, 5];
            let large_packet = vec![7_u8; 72];
            let (mut writer, mut reader) = tokio_io::duplex(256);

            writer
                .write_all(
                    &u32::try_from(small_packet.len())
                        .expect("small frame len fits")
                        .to_be_bytes(),
                )
                .await
                .expect("small frame header should write");
            writer
                .write_all(&small_packet)
                .await
                .expect("small frame payload should write");

            let mut frame_reader = FrameReader::new(4096, false);
            let first_len = frame_reader
                .read_frame_async(&mut reader)
                .await
                .expect("first frame should decode")
                .expect("first frame should be complete");
            assert_eq!(first_len, small_packet.len());
            assert_eq!(frame_reader.current_payload(), small_packet);
            frame_reader.finish_frame();

            writer
                .write_all(
                    &u32::try_from(large_packet.len())
                        .expect("large frame len fits")
                        .to_be_bytes(),
                )
                .await
                .expect("large frame header should write");
            writer
                .write_all(&large_packet)
                .await
                .expect("large frame payload should write");

            let second_len = frame_reader
                .read_frame_async(&mut reader)
                .await
                .expect("larger second frame should decode")
                .expect("second frame should be complete");
            assert_eq!(second_len, large_packet.len());
            assert_eq!(frame_reader.current_payload(), large_packet);
        });
    }

    /// Reads one frame of 3 payload bytes whose parts arrive as `parts`, with a pause before
    /// each part after the first. Returns whether the reader saw the first read as ready.
    async fn first_read_ready_with(
        observe: bool,
        wait_before_first: bool,
        parts: &[&[u8]],
    ) -> bool {
        let (mut writer, mut reader) = tokio_io::duplex(256);
        let mut frame_reader = FrameReader::new(4096, observe);
        let pause = || tokio::time::sleep(tokio::time::Duration::from_millis(20));
        let parts: Vec<Vec<u8>> = parts.iter().map(|part| part.to_vec()).collect();
        let write = async {
            for (index, part) in parts.iter().enumerate() {
                if index > 0 || wait_before_first {
                    pause().await;
                }
                writer.write_all(part).await.expect("part should write");
            }
        };
        let read = async {
            if !wait_before_first {
                // Let the first part arrive before the first read.
                tokio::task::yield_now().await;
            }
            loop {
                if let Some(len) = frame_reader
                    .read_frame_async(&mut reader)
                    .await
                    .expect("frame should decode")
                {
                    assert_eq!(len, 3);
                    return frame_reader.take_first_read_ready();
                }
            }
        };
        tokio::join!(write, read).1
    }

    #[test]
    fn first_read_ready_describes_only_the_first_read_of_a_frame() {
        let runtime = Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime should build");
        runtime.block_on(async {
            let header: &[u8] = &[0, 0, 0, 3];
            let payload: &[u8] = &[7, 8, 9];
            // The header waits in the socket and the payload comes later: ready.
            assert!(first_read_ready_with(true, false, &[header, payload]).await);
            // Only a part of the header waits: also ready, because bytes of the frame waited.
            assert!(
                first_read_ready_with(true, false, &[&header[..2], &header[2..], payload]).await
            );
            // Nothing waits at the first read, then the whole frame arrives at once: not ready.
            assert!(!first_read_ready_with(true, true, &[&[0, 0, 0, 3, 7, 8, 9]]).await);
            // Without observation the answer is always "not ready".
            assert!(!first_read_ready_with(false, false, &[header, payload]).await);
        });
    }
}
