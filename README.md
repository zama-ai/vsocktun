# vsocktun

`vsocktun` is a small utility that relays packets between a Linux TUN device
and one or more VSOCK streams.

It is designed for the Nitro Enclave deployment in this repository, where the
enclave gets an IP address on a private point-to-point subnet and all of its
traffic is forwarded through the parent instance over VSOCK. The parent now
also serves the enclave's tunnel CIDR, shard count, MTU, and rewritten
resolver config over an initial bootstrap exchange on that same VSOCK port.

## Architecture

`vsocktun` is a packet tunnel, not a TCP proxy.

That means:
- the inner gRPC peer connections stay end-to-end TCP connections
- `vsocktun` does not terminate or re-originate inner TCP flows
- packet boundaries are preserved explicitly by a small framing layer on top of
  the stream-oriented VSOCK transport
- when both ends support Linux virtio-net headers, `vsocktun` forwards raw TUN
  frames end-to-end so GSO and checksum metadata survive across VSOCK

The tunnel is organized around two levels:

- A **session** is one logical tunnel between enclave and parent.
- A **shard** is one TUN queue paired with one VSOCK stream.

Each shard carries a subset of the tunnel traffic. Using multiple shards avoids
forcing every inner flow through one ordered outer stream, which reduces head
of-line blocking under concurrent MPC traffic.

The TUN device is configured with Linux offload support through `tun-rs`. When
that succeeds on both sides, the tunnel carries raw TUN frames, including the
virtio-net metadata needed for TCP segmentation and checksum offload. If both
sides fall back to plain L3 TUN packets, the relay still works, but without the
same offload preservation.

## Responsibilities

`vsocktun` owns:
- creating the local multiqueue TUN device
- serving bootstrap tunnel configuration from the parent to the enclave
- connecting or accepting the VSOCK shard streams
- grouping the shard streams into one logical session
- forwarding packets between TUN queues and VSOCK streams
- installing enclave-side routes through the parent tunnel IP
- writing the enclave `/etc/resolv.conf` received from the parent bootstrap
- reconnecting from the enclave side when a session breaks

`vsocktun` does **not** own:
- IP address allocation policy
- NAT / masquerading
- ingress DNAT
- DNS forwarding

Those pieces are intentionally left to the surrounding shell scripts and Helm
templates used by the KMS deployment.

## Modes

`vsocktun` has two modes.

### Parent mode

The parent side creates the TUN device once, serves bootstrap requests on the
shared VSOCK port, and then listens for shard streams from the enclave. The
parent derives the enclave-side CIDR from `--tun-address` and
`--enclave-address` before returning it in bootstrap.

```bash
vsocktun parent \
  --tun-name vsocktun \
  --tun-address 10.118.0.1/24 \
  --enclave-address 10.118.0.2/24 \
  --vsock-port 2100 \
  --queues 32 \
  --tokio-worker-threads 8
```

### Enclave mode

The enclave side first bootstraps its TUN address, queue count, MTU, routes,
and resolver config from the parent, then creates its TUN device once and
repeatedly dials the parent until a full session is established.

```bash
vsocktun enclave \
  --parent-cid 3 \
  --tun-name vsocktun \
  --vsock-port 2100 \
  --tokio-worker-threads 8
```

## Key flags

- `--tun-name`: local TUN interface name
- `--vsock-port`: parent-side VSOCK port used first for bootstrap and then for
  shard sessions
- `--tokio-worker-threads`: number of Tokio runtime worker threads used to
  drive all shard tasks in the process
- `-v, --verbose`: raise log level from `info` to `debug`
- `-vv`: raise log level to `trace` and include per-packet forwarding summaries
- `--stats-interval-ms <N>` (both commands): log the packet counters every `N` ms as one `VSOCKTUN_STATS_V1` line at the `info` level. `0`, the default, means never.
- `--vsock-buffer-bytes <N>` sets the receive buffer of each shard stream. Both commands default to 1 MiB (1048576 bytes) and accept 262144 through 4294967295 bytes. Each side sets its own buffer, so pass the option to both commands to override both ends.

Parent-only:
- `--tun-address`: parent-side IPv4 address and prefix for the tunnel interface
- `--enclave-address`: enclave-side IPv4 address and prefix for the tunnel interface
- `--queues`: number of shards / TUN queues / VSOCK streams in the session
- `--mtu`: optional TUN MTU override propagated to the enclave bootstrap
- `--session-timeout-secs`: how long the parent waits for all shards of a new
  session to arrive and complete their initial session headers

Enclave-only:
- `--parent-cid`: VSOCK CID of the parent instance, normally `3` on Nitro
- `--reconnect-delay-ms`: delay before retrying a failed session

## Operational notes

- Both sides must use the same `--vsock-port`.
- The parent is the source of truth for enclave tunnel addressing, shard count,
  MTU, and resolver contents.
- Both sides must run compatible `vsocktun` protocol versions. Newer binaries
  reject older handshake versions during session setup.
- If peer TUN offload framing support differs between parent and enclave,
  session setup is rejected with an explicit log message instead of silently
  downgrading.
- The parent and enclave TUN addresses must be on the same point-to-point
  subnet.
- The parent-side runtime still needs IP forwarding and NAT configured outside
  `vsocktun`.
- The parent-side runtime still needs `dnsproxy` (or equivalent) configured
  outside `vsocktun`.

## Development

The Nix flake pins nixpkgs 26.11 and provides a development shell on x86_64
Linux, aarch64 Linux, and Apple Silicon macOS. Run `nix develop` to enter it,
or run `direnv allow` once from the repository root if you have direnv hooked
into your shell.

The shell includes the pinned Rust toolchain with `rustfmt`, `clippy`,
`rust-analyzer`, and Rust sources; a C compiler and `pkg-config`;
`cargo nextest`, `cargo audit`, and `cargo deny`; plus `nixfmt`, `nixd`,
`bash-language-server`, ShellCheck, and `jq`. On Linux it also includes
`iproute2`, `util-linux`, and `strace` for network tests and debugging, and
`skopeo`, `umoci`, and `cpio` for inspecting enclave image artifacts.

Run the Rust checks on Linux:

```sh
nix develop
cargo fmt --all -- --check
cargo clippy --locked --all-targets
cargo nextest run --locked
```

On macOS, use the shell for editing and formatting, and use a Linux VM for
native builds and tests. On Linux, `nix build` builds the release binary with
the same toolchain. The end-to-end tests are marked `#[ignore]` because they
need root, `/dev/net/tun`, VSOCK loopback support, and `iproute2`.

## Enclave image builders

The flake also provides the generic Nitro enclave plumbing used by service
repositories such as KMS:

- `packages.<system>.nitro-cli`, `enclave-kernel`, `enclave-bootstrap`,
  `enclave-eif-build`, and `enclave-parent-tools`
- `lib.<system>.enclave.mkRuntimeImage` adds vsocktun and an entrypoint to an
  application image, producing the image that becomes the EIF
- `lib.<system>.enclave.mkEifDerivation` unpacks the image tarball with
  `skopeo`/`umoci`, writes the bootstrap and customer initrds with `cpio`, and
  assembles the EIF with AWS's `eif_build`; no Docker daemon or external image
  cache is involved. The EIF artifacts are available directly in the Nix store.
- `lib.<system>.enclave.mkLauncherImage` builds a parent-side image containing
  nitro-cli, vsocktun, the parent networking tools, and an embedded EIF.
  Pass `eif = "${eifBuild}/enclave.eif";` to embed the output of
  `eifBuild = mkEifDerivation { inherit image; };`.

The EIF builder consumes the same docker-archive tarball that `mkRuntimeImage`
produces. It emits `enclave.eif`, `pcr.json` (PCR0-PCR2), and `sha256.txt`.
Because the image tar is an ordinary Nix input and the initrds and EIF are
separate derivations, the build is sandboxed, reproducible, and served from a
binary cache.

A service repository supplies its application image, entrypoint, and EIF; this
flake supplies the kernel, bootstrap, EIF tooling, nitro-cli, vsocktun, and the
image templates.

For vsocktun 0.2.6, build the enclave with Linux 6.18.68 or newer in the 6.18
series to include the fixes for
[CVE-2026-143532](https://www.openwall.com/lists/oss-security/2026/12/07/3)
(fixed in 6.18.67) and
[CVE-2026-145930](https://linuxcvetracker.com/cve/CVE-2026-145930/)
("DirtyWrap", fixed in 6.18.68).
The enclave kernel comes from the effective `nixpkgs` input. If that input has
an older 6.18 kernel, the flake builds Linux 6.18.68 from kernel.org instead, so
a service flake that makes vsocktun follow its own `nixpkgs` input also gets the
fixes.
Rebuilding with the updated kernel changes PCR1. Update any policies that pin
PCR1 before rolling out the new EIF.

### Build both Linux image architectures locally

On x86_64 Linux, build x86_64 images natively and cross-build aarch64 images.
On Apple Silicon, run Nix **inside a local aarch64 Linux VM**: build aarch64
images natively and cross-build x86_64 images inside that same VM. No remote
builder or x86_64 VM is needed. Run from a checkout of the consumer flake in
the guest and copy the resulting archive back to macOS if needed. The Darwin
flake outputs build standalone Linux binaries only, not EIFs or images.

A consumer such as KMS uses the same three builder functions for both
targets. Here `system` is the Linux system running the build and
`targetSystem` is the system that will run the image:

```nix
enclave =
  if system == targetSystem then
    vsocktun.lib.${system}.enclave
  else
    vsocktun.lib.${system}.cross.${targetSystem}.enclave;
```

Build the application binaries and base image for that same target. For a
cross build, use `pkgs.pkgsCross.aarch64-multiplatform` from x86_64 Linux
or `pkgs.pkgsCross.gnu64` from aarch64 Linux. The kernel, bootstrap, and
image contents target Linux on the selected architecture; `eif_build` and
archive tools run on the build machine.

From this repo, smoke-test both complete image pipelines on your Linux
machine or inside the Linux guest:

```sh
system="$(uname -m)-linux"
nix build --builders '' --no-link \
  ".#checks.$system.enclave-images" ".#checks.$system.enclave-images-cross"
```

The checks inspect both archives, check representative ELF binaries, and
verify the launcher contains the generated EIF. They don't boot an enclave.

## Packet counters

With `--stats-interval-ms <N>`, each side logs one line every `N` ms at the
`info` level. After the prefix of the log format, the line holds the marker
`VSOCKTUN_STATS_V1` and then `key=value` pairs:

```
 INFO VSOCKTUN_STATS_V1 role=enclave t_ms=1700000000000 shards=2 sessions=1 ... tun_to_vsock_packets=3 ...
```

A collector must search for the marker inside the line and must not expect it
at the start. With colours on, the log prefix also holds escape codes.

Without the option the forwarding loops do not count packets: they read no
clock and update no counter.

With the option each side also logs one line at its start with the queue
settings of its TUN device: the queue length in packets (`tx_queue_len`), the
number of queues (`tx_queues`) and the queueing discipline that the kernel
gives a new device (`default_qdisc`). A value that cannot be read, for example
in a network namespace without its own `/sys`, appears as `unknown`.

With the option each side also logs a line with the marker `VSOCKTUN_STALL_V1`
for a packet whose time reached 20 ms, for at most 16 packets between two stats
lines:

```
 INFO VSOCKTUN_STALL_V1 role=parent t_ms=1700000000123 dir=tun_to_vsock shard=7 write_us=31250 write_call_us=40 writes=2 bytes=65222
```

`t_ms` is the wall clock at the end of the write. Stalls of several shards, or of
both sides, at the same `t_ms` point to one cause for all of them. `write_us`
and `write_call_us` have the meaning of the counters with these names.

All values are running totals since the process started, unless the table says
otherwise. They continue when the tunnel reconnects. To get a rate, subtract
the values of two lines and divide by the difference of their `t_ms`.

Values for the process:

| Key | Meaning |
| --- | --- |
| `role` | `parent` or `enclave`: the side that wrote the line. |
| `t_ms` | Wall clock of that side when it wrote the line, in milliseconds since the Unix epoch. |
| `shards` | Number of shards. Constant. |
| `sessions` | Sessions established. 1 in a healthy run; each reconnect adds 1. |
| `session_errors` | Sessions that ended with an error. |
| `connect_failures` | Attempts to connect (enclave) or accept (parent) a session that produced none. |
| `cpu_user_ms`, `cpu_system_ms` | CPU time of the `vsocktun` process in user mode and in the kernel, from `/proc/self/stat`. Absent where that file does not exist. |
| `tun_tx_dropped` | Transmit drops of the TUN interface since it was created, from `/proc/net/dev`: packets that the kernel dropped on the way to `vsocktun`. Linux counts several causes in this one number. A full queue of the device, which means that `vsocktun` did not read fast enough, is one of them. The others are a queue with no reader attached, a filter that rejects the packet, and a failed allocation. Left out when `/proc/net/dev` cannot be read. |
| `tun_rx_dropped` | Packets that `vsocktun` wrote to the TUN device and that the kernel dropped, since the device was created. |
| `sched_lag_max_us` | Longest delay **since the previous line**, in microseconds, beyond the monitoring task’s requested 1 ms sleep. Other workers may continue forwarding packets during that delay. The timer has 1 ms resolution. |

Values for each direction. `<dir>` is `tun_to_vsock` (read from the TUN queue,
written to the VSOCK stream) or `vsock_to_tun` (the reverse). In the enclave,
`tun_to_vsock` is traffic that leaves the enclave. On the parent it is traffic
that goes into the enclave. Each value is the sum over all shards, unless the
table says otherwise.

| Key | Meaning |
| --- | --- |
| `<dir>_packets` | Packets forwarded. A packet counts when the destination has accepted its last byte. With raw TUN frames, one packet can carry several TCP segments. |
| `<dir>_bytes` | Bytes of those packets as read from the source, without the 4-byte length that `vsocktun` adds on the VSOCK stream. |
| `<dir>_reads` | Reads from the source that returned bytes. `vsocktun` reads from the VSOCK stream into a buffer, as much as the stream has. So one read can supply several small packets, and `vsock_to_tun_reads / vsock_to_tun_packets` can fall far below 1 under load. A large packet can need several reads. A packet from the TUN queue needs 1 read, so `tun_to_vsock_reads` is equal to `tun_to_vsock_packets`. |
| `<dir>_writes` | Write calls that those packets needed. Equal to `<dir>_packets` when the destination takes each packet in one call. A higher value means that the destination took some packets in parts, because its buffer was almost full. |
| `<dir>_write_us` | Time from the end of the read of a packet until the destination had accepted all of it, in microseconds, added up over the packets. It includes the write calls, the wait for the destination to accept data, and the wait of the task for a worker thread. It does not include the read, or the time the packet waited in a kernel queue before the read. |
| `<dir>_large_packets` | Packets that carry more than one segment. See `<dir>_segments`. |
| `<dir>_segments` | Segments that the packets carry: the number of packets that the same data needs on the wire. `vsocktun` computes it for each frame from the segment size in the virtio-net header and from the lengths in the IPv4 and TCP or UDP headers. Equal to `<dir>_packets` when the kernel batches nothing, and on a tunnel without raw TUN frames. |
| `<dir>_max_packet_bytes` | Size of the largest packet since the process started. Maximum over the shards. Not a sum. |
| `<dir>_write_max_us` | Longest time of one packet, measured like `<dir>_write_us`, **since the previous line**. Maximum over the shards. Not a running total. |
| `<dir>_input_ready` | Packets whose read was ready the first time `vsocktun` polled it: data of the packet was already waiting. For `vsock_to_tun` a packet counts when bytes of it were already in the receive buffer of `vsocktun` at the moment the previous packet was done. If the buffer was empty, the first read for the packet decides. Divide by `<dir>_packets` for the share of the forwarded packets. The share can be too low, because `vsocktun` learns of waiting data a moment late. A high share alone does not show a backlog or an overload: when 100 packets arrive together once a second, 99 of them are ready, and the tunnel is idle most of the time. Read it together with the packet rate and the write times. |
| `<dir>_write_call_us` | The part of `<dir>_write_us` that passed inside the write calls, in microseconds. The rest is waiting: for the destination to become writable, or for the runtime to run the task again. A write into the TUN queue is almost all call time, because the kernel does its work for the packet inside the call. A write into the VSOCK stream that waits for credit is mostly waiting. |
| `<dir>_slow_1ms`, `<dir>_slow_5ms`, `<dir>_slow_20ms` | Packets whose time, measured like `<dir>_write_us`, reached 1 ms, 5 ms and 20 ms. A packet that reaches a limit also counts for the lower limits. |
| `<dir>_packets_shard<i>` | `<dir>_packets` of shard `i` alone. |
| `<dir>_write_us_shard<i>` | `<dir>_write_us` of shard `i` alone. |

Useful ratios:

- `<dir>_bytes / <dir>_packets`: mean packet size.
- `<dir>_segments / <dir>_packets`: how many segments the kernel batches into one packet.
- `<dir>_write_us / <dir>_packets`: mean time that `vsocktun` holds a packet.
- `<dir>_writes - <dir>_packets`: number of partial writes.
- `vsock_to_tun_reads / vsock_to_tun_packets`: reads from the VSOCK stream for each packet. Below 1 when one read supplies several packets.

`vsocktun` does not drop packets, and it has no queue-length counters. What it
holds for each shard is small:

- From TUN to VSOCK: one packet.
- From VSOCK to TUN: a receive buffer of 256 KiB, or of one frame of the largest
  size when that is more. With the frame limit of a TUN device with offload
  (about 64 KiB) each receiving shard allocates 256 KiB. The buffer holds the
  bytes of one read from the stream, which can be several packets.

The kernel drops packets when a TUN queue is full. `tun_tx_dropped` counts
these drops, together with drops for other causes.

With packet counters enabled, each forwarded packet costs two clock reads to time the
whole write, plus two each time the runtime polls a write future for that packet.
A write that completes on its first poll costs four clock reads in total.

## Link test (experimental)

The link test measures the byte rate of the VSOCK link between an enclave and its parent. It sends plain bytes over VSOCK streams, with no TUN device, no TCP and no frames. Use it to learn what the link can carry, and compare the rate of the tunnel with that.

The parent listens, on a port that the tunnel does not use:

```sh
vsocktun linktest-parent --vsock-port 2102
```

The enclave runs the cases and prints one line for each:

```sh
vsocktun linktest-enclave --vsock-port 2102 --seconds 5 --streams 1,4,32 --buffer-bytes 0,1048576,4194304
```

A case is one combination of a receive buffer size (`--buffer-bytes`, where 0 keeps the kernel default), a stream count (`--streams`) and a direction (`--directions`, from `to-parent`, `to-enclave` and `both`). The defaults give 27 cases. Each case runs for a warm-up of one second and then for `--seconds`. Both sides write chunks of `--chunk-bytes` (default 65536, the size of the largest packet of the tunnel). Each stream has one blocking thread for each direction on each side.

A result line looks like this:

```
VSOCKTUN_LINKTEST_V1 streams=4 direction=both buffer_bytes=4194304 chunk_bytes=65536 seconds=5.001 to_parent_bytes=35956326400 to_parent_mb_per_s=7190.2 to_enclave_bytes=35900948480 to_enclave_mb_per_s=7178.6 enclave_cpu_ms=9220 parent_cpu_ms=9200
```

- `to_parent_*` and `to_enclave_*` count the bytes that the receiving side read in the measured time. MB is 10^6 bytes.
- `enclave_cpu_ms` and `parent_cpu_ms` are the CPU time of the two `vsocktun` processes in the measured time. They do not hold the time of the kernel threads of the VSOCK driver.
- A case that fails prints `error="..."` in place of the results, and the test goes on with the next case. A case fails when a stream cannot connect, when the parent does not answer, and when any thread of any stream stops before the end of the measured time, on either side. So a result always is for the stream count that its line shows.

Run the test while nothing else uses the link, or the result is the rate that the other traffic leaves. The parent keeps the byte counts of each case apart, so two enclaves that test against one parent at the same time do not count each other's bytes. They do share the link, and `parent_cpu_ms` is the time of the whole parent process.

The parent checks the sizes that a stream asks for against the limits of the command line (`--chunk-bytes` up to 16 MiB, `--buffer-bytes` 0 or at least 262144), and closes a stream that asks for more.

## Debugging

When traffic does not appear to flow through the tunnel:

- default output uses `info` for lifecycle and `error` for failures
- use `-v` to enable `debug` logs for session assembly, shard startup, and cancellation decisions
- use `-vv` to enable `trace` logs for packet direction and byte counts per shard
- packet logs intentionally omit payload contents and only report metadata

In this repository, those surrounding concerns are handled by:
- `docker/core/service/start_parent_proxies.sh`
- `docker/core/service/init_enclave.sh`
- `charts/kms-core/templates/_helpers.tpl`

## Example deployment shape

The current KMS deployment uses `vsocktun` like this:

- parent side:
  - bring up `vsocktun`
  - enable IP forwarding
  - add NAT / FORWARD rules
  - DNAT ingress ports into the enclave IP
  - run `dnsproxy`

- enclave side:
  - bring up `vsocktun`
  - fetch tunnel config and rewritten `resolv.conf` from the parent
  - let `vsocktun` install the local routes and resolver settings

This keeps `vsocktun` focused on one job: carrying packet traffic efficiently
between the enclave and its parent over VSOCK.
