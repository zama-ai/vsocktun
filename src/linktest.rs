//! Measures the byte rate of the VSOCK link between an enclave and its parent.
//!
//! Experimental. The test sends plain bytes over VSOCK streams: no TUN device, no TCP and no
//! frames. It answers what the link itself can carry, so that the rate of the tunnel can be
//! compared with it.
//!
//! The parent runs [`serve`] and the enclave runs [`run`]. The enclave opens the streams of a
//! case, and the first bytes of each stream are a [`Header`] that tells the parent what to do
//! with it. Each stream has one blocking thread for each direction on each side, so the result
//! does not depend on an async runtime.
//!
//! Each side counts the bytes that it receives, with one counter for each receiving thread.
//! The enclave reads the counters of the parent through [`Kind::Report`] streams, once after a
//! warm-up and once at the end of a case, while the streams still carry data. The rate of a
//! case is the difference of the two readings, so the bytes that wait in the buffers when the
//! streams start and stop do not count.
//!
//! A case has a result only if every thread of every stream, on both sides, still ran at the
//! second reading. The header carries the ID of its case, and the parent keeps the counters of
//! each case apart, so two enclaves that test at the same time do not count each other's bytes.

use crate::stats;
use crate::vsock::raise_receive_buffer;
use anyhow::{Context, Result, bail};
use clap::{Args, ValueEnum};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::Shutdown;
use std::process;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use vsock::{VMADDR_CID_ANY, VsockListener, VsockStream};

/// First bytes of each stream of the test.
const MAGIC: [u8; 4] = *b"VTLT";
const HEADER_BYTES: usize = 24;
/// Bytes of the answer to a [`Kind::Report`] stream: four `u64` values.
const REPORT_BYTES: usize = 32;
/// Size of the read buffer of a receiving thread.
const READ_BUFFER_BYTES: usize = 256 * 1024;
/// Largest size of a write. The parent allocates a buffer of the size that a header asks for.
const MAX_CHUNK_BYTES: u32 = 16 << 20;
/// Time that a case runs before the first reading of the counters.
const WARM_UP: Duration = Duration::from_secs(1);
/// Longest wait for the header of a new stream and for the answer to a report.
const CONTROL_TIMEOUT: Duration = Duration::from_secs(5);

/// What the parent does with a stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// The enclave sends and the parent reads.
    ToParent = 1,
    /// The parent sends and the enclave reads.
    ToEnclave = 2,
    /// Both sides send and read on the same stream.
    Both = 3,
    /// The parent answers with the counters of the case and closes the stream.
    Report = 4,
}

/// The request that opens a stream: its [`Kind`], the case that it belongs to, the receive
/// buffer that the parent must set for the stream (0 = keep the kernel default), and the size
/// of the writes of the parent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Header {
    kind: Kind,
    case_id: u64,
    buffer_bytes: u64,
    chunk_bytes: u32,
}

impl Header {
    fn encode(self) -> [u8; HEADER_BYTES] {
        let mut bytes = [0; HEADER_BYTES];
        bytes[..4].copy_from_slice(&MAGIC);
        bytes[4..8].copy_from_slice(&(self.kind as u32).to_be_bytes());
        bytes[8..12].copy_from_slice(&self.chunk_bytes.to_be_bytes());
        // The buffer size fits in 32 bits: the VSOCK driver accepts no larger buffer.
        bytes[12..16].copy_from_slice(&(self.buffer_bytes as u32).to_be_bytes());
        bytes[16..].copy_from_slice(&self.case_id.to_be_bytes());
        bytes
    }

    /// Parses a header and checks its sizes against the limits of the command line, so that
    /// the parent never allocates or sets what the enclave side could not ask for.
    fn decode(bytes: [u8; HEADER_BYTES]) -> Result<Self> {
        if bytes[..4] != MAGIC {
            bail!("not a stream of the link test");
        }
        let (words, _) = bytes.as_chunks::<4>();
        let word = |index: usize| u32::from_be_bytes(words[index]);
        let kind = match word(1) {
            1 => Kind::ToParent,
            2 => Kind::ToEnclave,
            3 => Kind::Both,
            4 => Kind::Report,
            other => bail!("unknown stream kind {other}"),
        };
        let (chunk_bytes, buffer_bytes) = (word(2), u64::from(word(3)));
        if kind == Kind::Report {
            if chunk_bytes != 0 || buffer_bytes != 0 {
                bail!("a report request with sizes");
            }
        } else {
            if !(1..=MAX_CHUNK_BYTES).contains(&chunk_bytes) {
                bail!("chunk size {chunk_bytes} is not in 1..={MAX_CHUNK_BYTES}");
            }
            if !valid_buffer_bytes(buffer_bytes) {
                bail!("buffer size {buffer_bytes} would shrink the buffer");
            }
        }
        Ok(Self {
            kind,
            case_id: (u64::from(word(4)) << 32) | u64::from(word(5)),
            buffer_bytes,
            chunk_bytes,
        })
    }
}

/// Returns whether the test may set a receive buffer of `bytes`: 0 keeps the kernel default,
/// and any other size must be one that `--vsock-buffer-bytes` accepts, which never shrinks a
/// buffer.
fn valid_buffer_bytes(bytes: u64) -> bool {
    bytes == 0
        || (crate::VSOCK_DEFAULT_BUFFER_BYTES..=crate::VSOCK_MAX_BUFFER_BYTES).contains(&bytes)
}

/// Bytes that one receiving thread read. Aligned so that two counters never share a cache
/// line: the threads of a case must not slow each other down through their counters.
#[derive(Default)]
#[repr(align(128))]
struct Counter(AtomicU64);

/// What one side knows of a case.
#[derive(Default)]
struct Case {
    /// One counter for each receiving thread that the case ever had.
    receivers: Mutex<Vec<Arc<Counter>>>,
    /// Number of threads that ended while the case was still wanted.
    ended: AtomicU64,
}

impl Case {
    fn new_receiver(&self) -> Arc<Counter> {
        let counter = Arc::<Counter>::default();
        self.receivers
            .lock()
            .expect("no thread panics with the lock")
            .push(counter.clone());
        counter
    }

    fn received(&self) -> u64 {
        let receivers = self
            .receivers
            .lock()
            .expect("no thread panics with the lock");
        receivers
            .iter()
            .map(|counter| counter.0.load(Ordering::Relaxed))
            .sum()
    }
}

/// A reading of the counters that the parent has for a case.
struct ParentReport {
    /// Time on the clock of the parent, in nanoseconds since the parent started.
    nanos: u64,
    /// CPU time of the parent process in user and kernel mode, in milliseconds. It does not
    /// hold the time of the kernel threads of the VSOCK driver. It is the time of the whole
    /// process: if two enclaves test at the same time, each sees the time for both.
    cpu_millis: u64,
    received: u64,
    /// Number of threads of the case that ended on the parent.
    ended: u64,
}

fn process_cpu_millis() -> u64 {
    stats::process_cpu_millis().map_or(0, |(user, system)| user + system)
}

/// Reads from `stream` until it ends or fails, and counts the bytes.
fn receive(mut stream: VsockStream, counter: &Counter) {
    let mut buffer = vec![0; READ_BUFFER_BYTES];
    let mut total = 0;
    loop {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => return,
            Ok(read) => {
                total += read as u64;
                // This thread is the only writer of its counter.
                counter.0.store(total, Ordering::Relaxed);
            }
        }
    }
}

/// Writes chunks of zero bytes to `stream` until a write fails or `stop` is set.
fn send(mut stream: VsockStream, chunk_bytes: usize, stop: &AtomicBool) {
    let chunk = vec![0; chunk_bytes];
    while !stop.load(Ordering::Relaxed) {
        if !matches!(stream.write(&chunk), Ok(written) if written > 0) {
            return;
        }
    }
}

/// Options of the parent side of the link test.
#[derive(Args, Debug)]
pub(crate) struct ParentArgs {
    /// VSOCK port to listen on. Must differ from the port of the tunnel.
    #[arg(long)]
    vsock_port: u32,
}

/// State of the parent: the cases that have a stream.
struct Parent {
    cases: Mutex<HashMap<u64, Arc<Case>>>,
    started: Instant,
    /// The parent never stops a sender by itself: a sender ends when the enclave closes.
    never: AtomicBool,
}

impl Parent {
    /// Returns the case of a new data stream, and forgets the cases that have no thread left.
    fn join_case(&self, case_id: u64) -> Arc<Case> {
        let mut cases = self.cases.lock().expect("no thread panics with the lock");
        cases.retain(|id, case| *id == case_id || Arc::strong_count(case) > 1);
        cases.entry(case_id).or_default().clone()
    }

    fn find_case(&self, case_id: u64) -> Option<Arc<Case>> {
        let cases = self.cases.lock().expect("no thread panics with the lock");
        cases.get(&case_id).cloned()
    }
}

/// Serves the streams of the link test until the process ends.
pub(crate) fn serve(args: ParentArgs) -> Result<()> {
    let listener = VsockListener::bind_with_cid_port(VMADDR_CID_ANY, args.vsock_port)
        .with_context(|| format!("failed to listen on VSOCK port {}", args.vsock_port))?;
    tracing::info!(
        vsock_port = args.vsock_port,
        "vsocktun(linktest-parent): listening"
    );
    let parent: &'static Parent = Box::leak(Box::new(Parent {
        cases: Mutex::default(),
        started: Instant::now(),
        never: AtomicBool::new(false),
    }));
    loop {
        let (stream, _) = listener
            .accept()
            .context("failed to accept a stream of the link test")?;
        thread::spawn(move || {
            if let Err(error) = serve_stream(stream, parent) {
                tracing::warn!("vsocktun(linktest-parent): stream failed: {error:#}");
            }
        });
    }
}

fn serve_stream(mut stream: VsockStream, parent: &'static Parent) -> Result<()> {
    stream.set_read_timeout(Some(CONTROL_TIMEOUT))?;
    let mut header = [0; HEADER_BYTES];
    stream.read_exact(&mut header).context("no header")?;
    stream.set_read_timeout(None)?;
    let header = Header::decode(header)?;

    if header.kind == Kind::Report {
        let case = parent
            .find_case(header.case_id)
            .context("report request for a case without streams")?;
        let mut report = [0; REPORT_BYTES];
        let values = [
            parent.started.elapsed().as_nanos() as u64,
            process_cpu_millis(),
            case.received(),
            case.ended.load(Ordering::Relaxed),
        ];
        for (slot, value) in report.as_chunks_mut::<8>().0.iter_mut().zip(values) {
            *slot = value.to_be_bytes();
        }
        stream.write_all(&report)?;
        return Ok(());
    }

    let case = parent.join_case(header.case_id);
    if header.buffer_bytes > 0 {
        raise_receive_buffer(&stream, header.buffer_bytes)?;
    }
    let chunk_bytes = header.chunk_bytes as usize;
    // Each thread counts its end and closes the stream. The enclave does not close a stream
    // before its last reading, so an end before that shows there as a failed case, and the
    // close makes the threads of the stream on the enclave side end too.
    let finish = |stream: &VsockStream, case: &Case| {
        case.ended.fetch_add(1, Ordering::Relaxed);
        let _ = stream.shutdown(Shutdown::Both);
    };
    let sender = if header.kind == Kind::ToParent {
        None
    } else {
        let (writer, handle, case) = (stream.try_clone()?, stream.try_clone()?, case.clone());
        Some(move || {
            send(writer, chunk_bytes, &parent.never);
            finish(&handle, &case);
        })
    };
    match (header.kind, sender) {
        (Kind::ToEnclave, Some(sender)) => sender(),
        (_, sender) => {
            // Cloned before the sender starts: a failure here then closes the whole stream.
            let handle = stream.try_clone()?;
            if let Some(sender) = sender {
                thread::spawn(sender);
            }
            let counter = case.new_receiver();
            receive(stream, &counter);
            finish(&handle, &case);
        }
    }
    Ok(())
}

/// Which way the bytes of a case go.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum Direction {
    ToParent,
    ToEnclave,
    Both,
}

impl Direction {
    fn kind(self) -> Kind {
        match self {
            Self::ToParent => Kind::ToParent,
            Self::ToEnclave => Kind::ToEnclave,
            Self::Both => Kind::Both,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::ToParent => "to_parent",
            Self::ToEnclave => "to_enclave",
            Self::Both => "both",
        }
    }
}

/// Options of the enclave side of the link test. The test runs one case for each combination
/// of a buffer size, a stream count and a direction.
#[derive(Args, Debug)]
pub(crate) struct EnclaveArgs {
    /// VSOCK port that `vsocktun linktest-parent` listens on.
    #[arg(long)]
    vsock_port: u32,
    #[arg(long, default_value_t = 3)]
    parent_cid: u32,
    /// Time in seconds that each case is measured, after a warm-up of one second.
    #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u64).range(1..=600))]
    seconds: u64,
    /// Stream counts to test.
    #[arg(long, value_delimiter = ',', default_values_t = [1, 4, 32], value_parser = clap::value_parser!(u16).range(1..=256))]
    streams: Vec<u16>,
    /// Receive buffer sizes in bytes to test, on both sides (0 = the kernel default).
    #[arg(long, value_delimiter = ',', default_values_t = [0, 1 << 20, 4 << 20], value_parser = parse_buffer_bytes)]
    buffer_bytes: Vec<u64>,
    /// Directions to test.
    #[arg(long, value_delimiter = ',', value_enum, default_values_t = [Direction::ToParent, Direction::ToEnclave, Direction::Both])]
    directions: Vec<Direction>,
    /// Size in bytes of each write. The default is the size of the largest packet of the tunnel.
    #[arg(long, default_value_t = 65_536, value_parser = clap::value_parser!(u32).range(1..=i64::from(MAX_CHUNK_BYTES)))]
    chunk_bytes: u32,
}

fn parse_buffer_bytes(text: &str) -> Result<u64, String> {
    let bytes: u64 = text.parse().map_err(|error| format!("{error}"))?;
    if valid_buffer_bytes(bytes) {
        Ok(bytes)
    } else {
        Err(format!(
            "must be 0 or in {}..={}",
            crate::VSOCK_DEFAULT_BUFFER_BYTES,
            crate::VSOCK_MAX_BUFFER_BYTES
        ))
    }
}

/// Runs all cases and prints one `VSOCKTUN_LINKTEST_V1` line for each to standard output.
///
/// A case that fails prints a line with `error=` and the test goes on with the next case.
pub(crate) fn run(args: EnclaveArgs) -> Result<()> {
    // The parent tells cases apart by their ID, also the cases of two enclaves of one parent
    // and of two runs of this command.
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos() as u64);
    let mut case_id = nanos ^ (u64::from(process::id()) << 32);
    for &buffer_bytes in &args.buffer_bytes {
        for &streams in &args.streams {
            for &direction in &args.directions {
                case_id = case_id.wrapping_add(1);
                let case = format!(
                    "VSOCKTUN_LINKTEST_V1 streams={streams} direction={} buffer_bytes={buffer_bytes} chunk_bytes={}",
                    direction.name(),
                    args.chunk_bytes
                );
                let header = Header {
                    kind: direction.kind(),
                    case_id,
                    buffer_bytes,
                    chunk_bytes: args.chunk_bytes,
                };
                match run_case(&args, header, streams) {
                    Ok(result) => println!("{case} {result}"),
                    Err(error) => println!("{case} error=\"{error:#}\""),
                }
            }
        }
    }
    Ok(())
}

fn connect(args: &EnclaveArgs, header: Header) -> Result<VsockStream> {
    let mut stream = VsockStream::connect_with_cid_port(args.parent_cid, args.vsock_port)
        .with_context(|| {
            format!(
                "failed to connect to CID {} port {}",
                args.parent_cid, args.vsock_port
            )
        })?;
    if header.buffer_bytes > 0 {
        raise_receive_buffer(&stream, header.buffer_bytes)?;
    }
    stream.write_all(&header.encode())?;
    Ok(stream)
}

fn read_parent_report(args: &EnclaveArgs, case_id: u64) -> Result<ParentReport> {
    let header = Header {
        kind: Kind::Report,
        case_id,
        buffer_bytes: 0,
        chunk_bytes: 0,
    };
    let mut stream = connect(args, header)?;
    stream.set_read_timeout(Some(CONTROL_TIMEOUT))?;
    let mut report = [0; REPORT_BYTES];
    stream
        .read_exact(&mut report)
        .context("no report from the parent")?;
    let value = |index: usize| u64::from_be_bytes(report.as_chunks::<8>().0[index]);
    Ok(ParentReport {
        nanos: value(0),
        cpu_millis: value(1),
        received: value(2),
        ended: value(3),
    })
}

/// The streams and threads of a running case on the enclave side. Dropping it stops the case.
struct RunningCase {
    case: Arc<Case>,
    stop: Arc<AtomicBool>,
    streams: Vec<VsockStream>,
    threads: Vec<thread::JoinHandle<()>>,
}

impl RunningCase {
    /// Starts a thread of the case. A thread that ends before the case stops counts as ended.
    fn spawn(&mut self, work: impl FnOnce(&AtomicBool) + Send + 'static) -> Result<()> {
        let (case, stop) = (self.case.clone(), self.stop.clone());
        let thread = thread::Builder::new().spawn(move || {
            work(&stop);
            if !stop.load(Ordering::Relaxed) {
                case.ended.fetch_add(1, Ordering::Relaxed);
            }
        })?;
        self.threads.push(thread);
        Ok(())
    }
}

impl Drop for RunningCase {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for stream in &self.streams {
            // Wakes the threads that wait in a read or a write.
            let _ = stream.shutdown(Shutdown::Both);
        }
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

fn run_case(args: &EnclaveArgs, header: Header, streams: u16) -> Result<String> {
    let mut running = RunningCase {
        case: Arc::default(),
        stop: Arc::default(),
        streams: Vec::new(),
        threads: Vec::new(),
    };
    for _ in 0..streams {
        let stream = connect(args, header)?;
        // All clones are made and the stream is kept before a thread starts: the drop of the
        // case can then always wake the threads of the stream.
        let clone = |wanted: bool| wanted.then(|| stream.try_clone()).transpose();
        let writer = clone(header.kind != Kind::ToEnclave)?;
        let reader = clone(header.kind != Kind::ToParent)?;
        running.streams.push(stream);
        if let Some(writer) = writer {
            let chunk_bytes = header.chunk_bytes as usize;
            running.spawn(move |stop| send(writer, chunk_bytes, stop))?;
        }
        if let Some(reader) = reader {
            let counter = running.case.new_receiver();
            running.spawn(move |_| receive(reader, &counter))?;
        }
    }

    let read_local = || {
        (
            Instant::now(),
            running.case.received(),
            process_cpu_millis(),
        )
    };
    thread::sleep(WARM_UP);
    let parent_before = read_parent_report(args, header.case_id)?;
    let (started, received_before, cpu_before) = read_local();
    thread::sleep(Duration::from_secs(args.seconds));
    let parent_after = read_parent_report(args, header.case_id)?;
    let (ended, received_after, cpu_after) = read_local();
    // Read before the case stops: from here on the threads end on purpose.
    let ended_early = (
        running.case.ended.load(Ordering::Relaxed),
        parent_after.ended,
    );
    drop(running);
    if ended_early != (0, 0) {
        bail!(
            "{} threads in the enclave and {} on the parent ended before the end of the case",
            ended_early.0,
            ended_early.1
        );
    }

    let megabytes_per_second = |bytes: u64, seconds: f64| {
        if seconds > 0.0 {
            bytes as f64 / 1e6 / seconds
        } else {
            0.0
        }
    };
    let enclave_seconds = (ended - started).as_secs_f64();
    let parent_seconds = parent_after.nanos.saturating_sub(parent_before.nanos) as f64 / 1e9;
    let to_parent = parent_after.received.saturating_sub(parent_before.received);
    let to_enclave = received_after - received_before;
    Ok(format!(
        "seconds={enclave_seconds:.3} to_parent_bytes={to_parent} to_parent_mb_per_s={:.1} \
         to_enclave_bytes={to_enclave} to_enclave_mb_per_s={:.1} enclave_cpu_ms={} parent_cpu_ms={}",
        megabytes_per_second(to_parent, parent_seconds),
        megabytes_per_second(to_enclave, enclave_seconds),
        cpu_after.saturating_sub(cpu_before),
        parent_after
            .cpu_millis
            .saturating_sub(parent_before.cpu_millis),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data_header() -> Header {
        Header {
            kind: Kind::Both,
            case_id: 0x0123_4567_89ab_cdef,
            buffer_bytes: 4 << 20,
            chunk_bytes: 65_536,
        }
    }

    #[test]
    fn header_survives_encoding() {
        for kind in [Kind::ToParent, Kind::ToEnclave, Kind::Both] {
            let header = Header {
                kind,
                ..data_header()
            };
            assert_eq!(Header::decode(header.encode()).unwrap(), header);
        }
        let report = Header {
            kind: Kind::Report,
            case_id: u64::MAX,
            buffer_bytes: 0,
            chunk_bytes: 0,
        };
        assert_eq!(Header::decode(report.encode()).unwrap(), report);
    }

    #[test]
    fn header_of_another_protocol_is_rejected() {
        assert!(Header::decode([0; HEADER_BYTES]).is_err());
        let mut unknown_kind = data_header().encode();
        unknown_kind[7] = 9;
        assert!(Header::decode(unknown_kind).is_err());
    }

    #[test]
    fn header_with_sizes_outside_the_command_line_limits_is_rejected() {
        let with = |chunk_bytes: u32, buffer_bytes: u64| {
            Header::decode(
                Header {
                    chunk_bytes,
                    buffer_bytes,
                    ..data_header()
                }
                .encode(),
            )
        };
        assert!(with(1, 0).is_ok());
        assert!(with(MAX_CHUNK_BYTES, crate::VSOCK_DEFAULT_BUFFER_BYTES).is_ok());
        assert!(with(0, 0).is_err());
        assert!(with(MAX_CHUNK_BYTES + 1, 0).is_err());
        assert!(with(u32::MAX, 0).is_err());
        assert!(with(65_536, 4096).is_err());

        let report_with_sizes = Header {
            kind: Kind::Report,
            ..data_header()
        };
        assert!(Header::decode(report_with_sizes.encode()).is_err());
    }

    #[test]
    fn buffer_size_must_not_shrink_a_buffer() {
        assert_eq!(parse_buffer_bytes("0"), Ok(0));
        assert_eq!(parse_buffer_bytes("262144"), Ok(262_144));
        assert!(parse_buffer_bytes("4096").is_err());
        assert!(parse_buffer_bytes("4294967296").is_err());
    }

    #[test]
    fn parent_keeps_cases_apart_and_forgets_finished_ones() {
        let parent = Parent {
            cases: Mutex::default(),
            started: Instant::now(),
            never: AtomicBool::new(false),
        };
        let first = parent.join_case(1);
        first.new_receiver().0.store(100, Ordering::Relaxed);
        let second = parent.join_case(2);
        second.new_receiver().0.store(7, Ordering::Relaxed);
        second.new_receiver().0.store(8, Ordering::Relaxed);
        assert_eq!(parent.find_case(1).unwrap().received(), 100);
        assert_eq!(parent.find_case(2).unwrap().received(), 15);

        // A case stays known while a thread holds it, and until another case starts.
        drop(first);
        assert!(parent.find_case(1).is_some());
        let _third = parent.join_case(3);
        assert!(parent.find_case(1).is_none());
        assert!(parent.find_case(2).is_some());
    }
}
