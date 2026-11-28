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
use std::pin::Pin;
use std::task::Poll;
use tokio::io::ReadBuf;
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

/// Incremental decoder for framed TUN payloads read from a VSOCK byte stream.
///
/// It keeps enough state to resume a partially read frame without assuming that
/// every socket read returns a whole frame.
#[derive(Debug)]
pub(crate) struct FrameReader {
    header: [u8; 4],
    header_read: usize,
    max_payload_bytes: usize,
    payload: Vec<u8>,
    payload_len: usize,
    payload_read: usize,
    frame_ready: bool,
    /// Whether the reader counts the reads of each frame and notes if the first one was ready
    /// at its first poll. Only the packet counters use the results.
    observe_reads: bool,
    /// Whether the first read of the current frame was ready at its first poll. `None` before
    /// that poll, and when `observe_reads` is off.
    first_read_ready: Option<bool>,
    /// Reads of the current frame that returned bytes. Stays 0 when `observe_reads` is off.
    reads: u64,
}

impl FrameReader {
    /// Prepares a reader that rejects frames larger than one local TUN packet
    /// buffer. With `observe_reads` it counts the reads of each frame and notes whether the
    /// first one was ready at its first poll. See [`FrameReader::reads`] and
    /// [`FrameReader::take_first_read_ready`].
    pub(crate) fn new(max_payload_bytes: usize, observe_reads: bool) -> Self {
        Self {
            header: [0_u8; 4],
            header_read: 0,
            max_payload_bytes,
            payload: Vec::new(),
            payload_len: 0,
            payload_read: 0,
            frame_ready: false,
            observe_reads,
            first_read_ready: None,
            reads: 0,
        }
    }

    /// Returns whether the first read of the current frame was ready at its first poll. If it
    /// was, bytes of the frame were already waiting in the socket. Returns `false` when the
    /// reader does not observe its reads. Call it once for each frame, before
    /// [`FrameReader::finish_frame`].
    pub(crate) fn take_first_read_ready(&mut self) -> bool {
        self.first_read_ready.take().unwrap_or(false)
    }

    /// Returns the number of reads that the current frame has needed so far: the reads from
    /// the socket that returned bytes of it. Returns 0 when the reader does not observe its
    /// reads.
    pub(crate) fn reads(&self) -> u64 {
        self.reads
    }

    /// Borrows the payload from the most recently completed frame.
    ///
    /// The borrow stays valid until [`FrameReader::finish_frame`] starts the
    /// next packet.
    pub(crate) fn current_payload(&self) -> &[u8] {
        debug_assert!(
            self.frame_ready,
            "current_payload requires a completed frame"
        );
        &self.payload[..self.payload_len]
    }

    /// Marks the current frame as consumed while keeping any allocated storage
    /// for reuse by the next packet.
    pub(crate) fn finish_frame(&mut self) {
        self.header = [0_u8; 4];
        self.header_read = 0;
        self.payload.clear();
        self.payload_len = 0;
        self.payload_read = 0;
        self.frame_ready = false;
        if self.observe_reads {
            self.first_read_ready = None;
            self.reads = 0;
        }
    }

    fn begin_payload(&mut self) -> io::Result<()> {
        let payload_len = u32::from_be_bytes(self.header) as usize;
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

        self.payload.clear();
        if self.payload.capacity() < payload_len {
            self.payload.reserve(payload_len);
        }
        self.payload_len = payload_len;
        self.payload_read = 0;
        Ok(())
    }

    async fn read_payload_async<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
    ) -> io::Result<usize> {
        debug_assert_eq!(self.payload.len(), self.payload_read);

        let remaining = self.payload_len.saturating_sub(self.payload_read);
        let read = poll_fn(|cx| {
            let spare = self.payload.spare_capacity_mut();
            let available = spare.len();
            let to_read = remaining.min(available);
            let mut read_buf = ReadBuf::uninit(&mut spare[..to_read]);
            match Pin::new(&mut *reader).poll_read(cx, &mut read_buf) {
                Poll::Ready(Ok(())) => Poll::Ready(Ok(read_buf.filled().len())),
                Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
                Poll::Pending => Poll::Pending,
            }
        })
        .await?;

        // Safety: `poll_read` initialized exactly `read` bytes into the slice borrowed from
        // `spare_capacity_mut`, and the vector length tracked initialized bytes before the call.
        unsafe {
            self.payload.set_len(self.payload_read + read);
        }
        self.payload_read += read;
        Ok(read)
    }

    /// Advances decoding by reading as many bytes as are currently available.
    ///
    /// Returns `Ok(None)` while the frame is still incomplete and `Ok(Some(len))`
    /// once a full packet payload is ready in [`FrameReader::current_payload`].
    pub(crate) async fn read_frame_async<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
    ) -> io::Result<Option<usize>> {
        if self.header_read < self.header.len() {
            let read = if self.observe_reads && self.header_read == 0 {
                // The first read of a frame. The reader notes at the first poll whether the
                // read was ready, and keeps the answer. So the answer survives when the caller
                // drops this future and calls again.
                let first_read_ready = &mut self.first_read_ready;
                let mut read = std::pin::pin!(reader.read(&mut self.header));
                poll_fn(|context| {
                    let poll = read.as_mut().poll(context);
                    first_read_ready.get_or_insert(poll.is_ready());
                    poll
                })
                .await
            } else {
                reader.read(&mut self.header[self.header_read..]).await
            };
            match read {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "vsock shard closed while reading packet header",
                    ));
                }
                Ok(read) => {
                    self.header_read += read;
                    if self.observe_reads {
                        self.reads += 1;
                    }
                }
                Err(err) => return Err(err),
            }

            if self.header_read < self.header.len() {
                return Ok(None);
            }

            self.begin_payload()?;
        }

        match self.read_payload_async(reader).await {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "vsock shard closed while reading packet payload",
                ));
            }
            Ok(_read) => {
                if self.observe_reads {
                    self.reads += 1;
                }
            }
            Err(err) => return Err(err),
        }

        if self.payload_read < self.payload_len {
            return Ok(None);
        }

        self.frame_ready = true;
        Ok(Some(self.payload_len))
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

    fn frame_reader_payload_capacity(reader: &FrameReader) -> usize {
        reader.payload.capacity()
    }

    fn read_frame<R: Read>(reader: &mut FrameReader, input: &mut R) -> io::Result<Option<usize>> {
        loop {
            if reader.header_read < reader.header.len() {
                match input.read(&mut reader.header[reader.header_read..]) {
                    Ok(0) => {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "vsock shard closed while reading packet header",
                        ));
                    }
                    Ok(read) => {
                        reader.header_read += read;
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                    Err(err) => return Err(err),
                }

                if reader.header_read < reader.header.len() {
                    continue;
                }

                reader.begin_payload()?;
                reader.payload.resize(reader.payload_len, 0);
            }

            match input.read(&mut reader.payload[reader.payload_read..reader.payload_len]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "vsock shard closed while reading packet payload",
                    ));
                }
                Ok(read) => {
                    reader.payload_read += read;
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                Err(err) => return Err(err),
            }

            if reader.payload_read < reader.payload_len {
                continue;
            }

            reader.frame_ready = true;
            return Ok(Some(reader.payload_len));
        }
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
        let mut frame = vec![0_u8, 0, 0, 0, 1, 2, 3, 4, 5];
        let mut outgoing =
            PendingSliceWrite::framed(&mut frame).expect("packet should fit into framed payload");
        let mut file = tempfile().expect("temporary file should be created");

        while !write_pending_slice(&mut outgoing, &mut file)
            .expect("packet should write to temporary file")
        {}

        reset_file(&mut file).expect("temporary file should rewind");
        let mut reader = FrameReader::new(4096, false);
        let decoded_len = read_frame(&mut reader, &mut file)
            .expect("reader should decode file-backed packet")
            .expect("reader should produce one packet");
        let decoded = reader.current_payload();

        assert_eq!(decoded_len, packet.len());
        assert_eq!(decoded, packet);
    }

    #[test]
    fn frame_reader_keeps_payload_storage_after_completed_frame() {
        // This guards the reuse path that avoids reallocating for every packet on
        // long-lived shard streams.
        let packet = [9_u8, 8, 7, 6, 5];
        let mut frame = vec![0_u8, 0, 0, 0, 9, 8, 7, 6, 5];
        let mut outgoing =
            PendingSliceWrite::framed(&mut frame).expect("packet should fit into framed payload");
        let mut file = tempfile().expect("temporary file should be created");

        while !write_pending_slice(&mut outgoing, &mut file)
            .expect("packet should write to temporary file")
        {}

        reset_file(&mut file).expect("temporary file should rewind");
        let mut reader = FrameReader::new(4096, false);
        let _decoded_len = read_frame(&mut reader, &mut file)
            .expect("reader should decode file-backed packet")
            .expect("reader should produce one packet");
        let capacity_before_finish = frame_reader_payload_capacity(&reader);

        assert!(capacity_before_finish >= packet.len());
        reader.finish_frame();
        assert_eq!(
            frame_reader_payload_capacity(&reader),
            capacity_before_finish
        );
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
