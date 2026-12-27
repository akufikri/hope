# Blood feasibility spike results

## Environment and pin

- OS/arch: `Darwin dev.local 27.2.0`, `arm64` (Apple Silicon; `uname -a`).
- Compiler: `blood 0.0.23 (#d1b78d0b, store vintage #ce5d0f30)`.
- `command -v blood` returned `$HOME/.local/bin/blood`; that file is a
  shell wrapper which executes `$HOME/.blood/bin/blood` and sets `BLOOD_CC`.
- Upstream repo: `https://github.com/anomalyco/blood`; tag `v0.0.23` resolves to
  commit `f3fc22cb0beab5bef698feaf274a7d472deb61af` (observed from the clone:
  `git -C upstream rev-parse 'v0.0.23^{commit}'`).
- Provenance caveat: installed compiler's 8-character build stamp is `d1b78d0b`,
  not the upstream v0.0.23 tag's `f3fc22cb` prefix. The installed compiler reports
  v0.0.23, but the binary's exact source commit was not established. The local
  source checkout in `core/blood/spike/upstream/` sits at `f2ccaa78feac6cb246e910c4aa8db4b719ddf5d5`
  (`git describe`: `v0.0.23-1311-gf2ccaa78`); the release tag was fetched separately
  to pin the version source.

## Discovery and setup commands

Compiler was already installed; no brew/cargo installation was attempted. Commands
and observed output:

```text
$ command -v blood
$HOME/.local/bin/blood
$ blood --version
blood 0.0.23 (#d1b78d0b, store vintage #ce5d0f30)
$ brew list --versions blood
[no output]
$ cargo search blood --limit 5
blood = "0.1.1" ... # linear algebra library written in rust
blood-language-server = "0.0.23" ...
```

Upstream pin/source retrieval:

```sh
git ls-remote https://github.com/anomalyco/blood.git refs/tags/v0.0.23
# f3fc22cb0beab5bef698feaf274a7d472deb61af refs/tags/v0.0.23

git clone https://github.com/anomalyco/blood.git core/blood/spike/upstream
git -C core/blood/spike/upstream fetch --depth=1 origin tag v0.0.23
git -C core/blood/spike/upstream rev-parse 'v0.0.23^{commit}'
# f3fc22cb0beab5bef698feaf274a7d472deb61af
```

The spike package and native build commands:

```sh
cd core/blood/spike
blood new . --name hope_blood_spike
blood build hope_blood_spike.main -o blood-worker
blood build hope_blood_spike.socket_probe.main -o socket-probe
blood test --engine native
# ok listed=0 picked=3 executed=3 passed=3 failed=0 skipped=0 refused=0
```

## API map evidence

Commands ran from `core/blood/spike`.

Sockets / net:

```text
$ blood map --sig 'std.net.*'
error: no match for 'std.net.*'
$ blood map --sig 'std.os.*unix*'
std/os/unix.blood:
  pub const std.os.AF_UNIX: i32
  pub const std.os.UNIX_PATH_MAX: u64
  pub struct std.os.UnixPeer
  pub fn std.os.unix_accept(listener: std.os.Fd) -> std.os.Fd needs { std.os.Libc } fails { std.os.Errno }
  pub fn std.os.unix_connect(path: str) -> std.os.Fd needs { std.os.Libc } fails { std.os.Errno }
  pub fn std.os.unix_connect_nonblocking(path: str) -> std.os.Fd needs { std.os.Libc } fails { std.os.Errno }
  pub fn std.os.unix_listen(path: str, backlog: i32) -> std.os.Fd needs { std.os.Libc } fails { std.os.Errno }
  pub fn std.os.unix_listen_with_mode(path: str, backlog: i32, mode: u32) -> std.os.Fd needs { std.os.Libc } fails { std.os.Errno }
  pub fn std.os.unix_pair() -> (std.os.Fd, std.os.Fd) needs { std.os.Libc } fails { std.os.Errno }
  pub fn std.os.unix_pair_nonblocking() -> (std.os.Fd, std.os.Fd) needs { std.os.Libc } fails { std.os.Errno }
  pub fn std.os.unix_peer(fd: std.os.Fd) -> std.os.UnixPeer needs { std.os.Libc } fails { std.os.Errno }
$ blood map --sig 'std.os.*socket*'
std/os/net.blood:
  pub const std.os.SOL_SOCKET: i32
  pub fn std.os.socket_of(ty: i32) -> i32 needs { std.os.Libc } fails { std.os.Errno }
  pub fn std.os.socket_of_v6(ty: i32) -> i32 needs { std.os.Libc } fails { std.os.Errno }
  pub fn std.os.socket_stream() -> i32 needs { std.os.Libc } fails { std.os.Errno }
$ blood map --sig 'std.sys.Net.*'
std/sys/net.blood:
  pub layer std.sys.Net.Live: std.sys.Net
  pub fn std.sys.Net.close_quiet(move fd: std.os.Fd) needs { std.sys.Net }
  pub fn std.sys.Net.recv(fd: std.os.Fd, mut into: std.bytes.Bytes) -> u64 needs { std.sys.Net } fails { std.sys.IoError }
  pub fn std.sys.Net.sendfile(fd: std.os.Fd, file: std.os.Fd, offset: u64, len: u64) -> u64 needs { std.sys.Net, std.sys.Fs } fails { std.sys.IoError }
$ blood show --docs std.sys.Net.send
fn std.sys.Net.send(fd: std.os.Fd, bytes: [u8]) fails { IoError }
```

I/O, bytes and process:

```text
$ blood map --sig 'std.sys.Stdio.*'
std.sys.Stdio.read_all_bytes(cap: u64) -> std.bytes.Bytes needs { std.sys.Stdio } fails { std.sys.IoError }
std.sys.Stdio.write_out(bytes: [u8]) fails { IoError }
$ blood show --docs std.sys.Stdio.read_in
fn std.sys.Stdio.read_in(mut into: std.bytes.Bytes) -> u64 fails { IoError }
Reads once from standard input onto the end of into; returns 0 at EOF.
$ blood show --docs std.sys.Stdio.read_all_bytes
pub fn std.sys.Stdio.read_all_bytes(cap: u64) -> std.bytes.Bytes needs { std.sys.Stdio } fails { std.sys.IoError }
Reads standard input to its end, bounded by cap; refuses overflow with IoError.
$ blood show --docs std.bytes.load_u32_be
pub fn std.bytes.load_u32_be(bytes: [u8], at: u64) -> u32
The four bytes at..at + 4 as a big-endian u32, at any alignment.
$ blood show --docs std.text.from_utf8_slice
pub fn std.text.from_utf8_slice(bytes: [u8]) -> str fails { std.Malformed }
$ blood map --sig 'std.sys.Process.*'
std/sys/process.blood:
  pub layer std.sys.Process.Test: std.sys.Process
  pub fn std.sys.Process.run(cmd: std.sys.Command) -> std.sys.Output from {} needs { std.sys.Process } fails { std.sys.IoError, std.sys.Nonzero }
$ blood show --docs std.sys.Process.kill
fn std.sys.Process.kill(pid: u64, sig: i32) fails { std.os.Errno }
Sends sig to process pid ... On Windows ... 0xC000_0009 (SIGKILL) ...
$ blood show --docs std.sys.Process.pid
fn std.sys.Process.pid() -> u32
$ blood map --sig 'std.sys.*spawn*'
std/sys/process/capture.blood:
  pub fn std.sys.spawn_io(cmd: std.sys.Command, options: std.sys.SpawnOptions) -> std.sys.IoChild needs { std.sys.Process } fails { std.sys.IoError }
  pub fn std.sys.spawn_stdin(cmd: std.sys.Command) -> std.sys.PipeChild needs { std.sys.Process } fails { std.sys.IoError }
  pub fn std.sys.spawn_stdin_raw(cmd: std.sys.RawCommand, opts: std.sys.SpawnOptions) -> std.sys.PipeChild needs { std.sys.Process } fails { std.sys.IoError }
$ blood map --sig 'std.os.*kill*'
error: no match for 'std.os.*kill*'
```

Time, timeout, cancellation and signals:

```text
$ blood show --docs std.sys.timeout
pub fn std.sys.timeout(mut cmd: std.sys.Command, ns: u64)
Sets cmd's run budget: a child still running past ns nanoseconds is killed and the run
fails IoError (TimedOut).
$ blood map --sig 'std.tasks.*'
std/tasks.blood:
  pub fn CancelSource.cancel(s: CancelSource)
  pub fn CancelSource.close(move s: CancelSource)
  pub fn CancelSource.is_cancelled(s: CancelSource) -> bool
  pub fn CancelSource.new() -> CancelSource
  pub fn CancelToken.cancel(tok: CancelToken) needs { Tasks }
  pub fn CancelToken.wait_timeout(tok: CancelToken, timeout_ns: u64) -> bool needs { Tasks }
  pub fn Task.cancel<T, E>(move t: Task<T, E>) needs { Tasks }
  pub fn Task.join<T: ?Discard, E>(move t: Task<T, E>) -> std.Result<T, E> needs { Tasks }
  pub fn std.tasks.sleep(d: std.time.Duration) needs { Tasks } fails { Cancelled }
$ blood map --sig 'std.time.*'
std.time.sleep(d: std.time.Duration) needs { std.sys.Clock }
std.time.Timer.start() needs { std.sys.Clock }
$ blood show --docs std.sys.Signals.open
fn std.sys.Signals.open(signals: std.Vec<Signal>) -> SignalWatcher fails { IoError }
$ blood show --docs std.sys.Signals.wait
fn std.sys.Signals.wait(w: SignalWatcher, timeout_ns: std.Option<u64>) -> std.Option<Signal> fails { IoError }
$ blood show --docs std.sys.Signals.try_recv
fn std.sys.Signals.try_recv(w: SignalWatcher) -> std.Option<Signal> fails { IoError }
$ blood show --docs std.sys.Signals.close
fn std.sys.Signals.close(move w: SignalWatcher) fails { IoError }
$ blood map --sig 'std.sys.signal*'
std/sys/signals.blood:
  pub enum std.sys.Signal
  pub fn std.sys.Signal.from_number(n: i32) -> std.Option<std.sys.Signal>
  pub fn std.sys.Signal.mask_bit(s: std.sys.Signal) -> u8
  pub fn std.sys.Signal.number(s: std.sys.Signal) -> i32
  pub linear struct std.sys.SignalWatcher
  pub fn std.sys.SignalWatcher.close(move w: std.sys.SignalWatcher) needs { std.sys.Signals } fails { std.sys.IoError }
  pub service std.sys.Signals default std.sys.Signals.Live
```

`Stdio` has `read_in` (single read) and `read_all_bytes(cap)`, not a dedicated
`read_exact`; the worker uses bounded `read_all_bytes` plus exact length checking.
There is no free `std.os.*kill*` function; signal sending is the service member
`std.sys.Process.kill(pid, sig)`, and signal watching is `std.sys.Signals`.

## Test matrix

| Capability | Result | Evidence |
|---|---|---|
| Native executable | PASS | `blood build hope_blood_spike.main -o blood-worker` built a Mach-O arm64 executable; worker ran. |
| JSON parse/encode | PASS | A framed `{"value":41}` request returned `{"value":42,"worker":"blood"}`. |
| Framed stdio, valid and max size | PASS | Worker reads one bounded buffer to EOF (`read_all_bytes(1048580)`), checks 4-byte big-endian length via `load_u32_be`, max 1 MiB, exact total length, UTF-8, then JSON. Normal and exactly 1 MiB body frames passed. |
| Framed stdio, malformed/truncated/empty/invalid UTF-8 | PASS (rejects) | Empty, 2-byte header, declared-5/body-2, declared-0/body-1, and 1 MiB declared-with-no-body frames exit 1 with `hope_blood_spike.FrameError`; invalid UTF-8 exits 1 with `std.Malformed`; valid envelope with malformed JSON exits 1 with `std.json.Bad`. |
| Framed stdio, oversized | PASS (rejects) | Declared body length 1,048,577 exits 1 with `FrameError`; physical body over the bounded read cap exits 1 with `std.sys.IoError`. |
| Local socket (in-process socketpair) | PASS | Every worker invocation uses `std.os.unix_pair`, sends byte `P` through `std.sys.Net.send`, receives it through `recv`, checks it, and closes both FDs. |
| Local socket (separate listener/client processes) | PASS | `socket_probe.blood` listens on a Unix-domain path with `std.os.unix_listen`, accepts with `std.os.unix_accept`, receives `P`, sends `Q`; a second `socket-probe connect` process connects with `std.os.unix_connect`, sends `P`, receives `Q`. Both exited 0; socket path was unlinked. Missing endpoint exits 1 with `std.os.Errno`; bad args exit 1 with `ProbeError`. |
| Native child launch | PASS | Requests other than values 7 and 8 invoke `/usr/bin/true`; valid worker response follows. |
| Child nonzero propagation | PASS | Framed `{"value":7}` invokes `/usr/bin/false`; process exits 1 and stderr is `blood failure: std.sys.Nonzero`. |
| Process timeout | PASS | Framed `{"value":8}` runs `/bin/sleep 2` with `std.sys.timeout(..., 1000000)`; measured elapsed 0.005 s, exit 1, stderr `blood failure: std.sys.IoError`. |
| Cancellation primitive | PASS (primitive) | `CancelSource.new(); cancel(); is_cancelled()` test passed under `blood test --engine native`. Blocking-task cancellation was not exercised. |
| Signal send API | PASS | `std.sys.Process.kill(std.sys.Process.pid().to_u64(), std.os.SIGUSR1)` delivered a self-signal read by `std.sys.Signals.wait`; test `process kill delivers a watched self signal` passed. |
| Signal watcher | PASS | Live `std.sys.Signals.open([.Usr1])` + `wait(..., 1 s)` observed `Usr1` under `blood test --engine native`. |
| External worker termination (harness) | PASS (harness) | Worker blocked mid-frame on a partial 4-byte header + 10-byte body; SIGTERM returned `-15` (shell wait status 143), SIGKILL returned `-9` (137); stderr empty both times. This tests OS/harness termination, not internal crash recovery. |
| Worker crash recovery | NOT TESTED / N/A | No supervisor or restart/recovery logic exists in the spike; external kill merely terminates the worker. Empty/truncated input after termination is rejected with `FrameError` exit 1. |
| Concurrent worker processes | PASS (basic) | Eight shell-launched worker processes returned values 2 through 9. Blood `Tasks` parallel scheduling was not tested. |
| Cross-platform / TCP sockets | N/A / NOT TESTED | Only macOS arm64 and Unix-domain sockets were tested; `std.os.AF_INET`/`AF_INET6`/`socket_stream` map entries exist but TCP listener/client was not exercised. |
| Startup/RSS | MEASURED, rough | `/usr/bin/time -l` observed 0.01 s and 2,490,368-byte maximum RSS for one invocation of each worker; resolution and shell/pipe overhead dominate. |
| Throughput | MEASURED, rough | 1,000 sequential starts: Blood 4.97 s; Rust 4.56 s. Both launch `/usr/bin/true`; Rust uses manual field extraction, so this is not an equivalent JSON benchmark. |

Raw runs:

```text
$ blood build hope_blood_spike.main -o blood-worker
ok: built hope_blood_spike.main -> blood-worker
$ blood check
ok: check
$ blood test --engine native
ok listed=0 picked=3 executed=3 passed=3 failed=0 skipped=0 refused=0
$ blood test --list
hope_blood_spike.cancel source can be cancelled (depth 0, Direct) native
hope_blood_spike.json request increments value (depth 0, Direct) native
hope_blood_spike.process kill delivers a watched self signal (depth 0, Direct) native
```

Framed worker runs (`blood-worker`):

```text
$ printf '%s' '{"value":41}' | perl -0777 -ne 'print pack("N",length($_)), $_' | ./blood-worker
{"value":42,"worker":"blood"} ; exit 0
$ python3 -c 'import sys; b=b"{\"value\":41}"; b+=b" "*(1048576-len(b)); sys.stdout.buffer.write(len(b).to_bytes(4,"big")+b)' | ./blood-worker
{"value":42,"worker":"blood"} ; exit 0
$ printf '%s' '{"x":}' | perl -0777 -ne 'print pack("N",length($_)), $_' | ./blood-worker
blood failure: std.json.Bad ; exit 1
$ printf '\0\0\0\5{}' | ./blood-worker
blood failure: hope_blood_spike.FrameError ; exit 1
$ ./blood-worker </dev/null
blood failure: hope_blood_spike.FrameError ; exit 1
$ printf '\x00\x00' | ./blood-worker
blood failure: hope_blood_spike.FrameError ; exit 1
$ printf '\x00\x00\x00\x01\xff' | ./blood-worker
blood failure: std.Malformed ; exit 1
$ printf '\x00\x00\x00\x00x' | ./blood-worker
blood failure: hope_blood_spike.FrameError ; exit 1
$ printf '\x00\x00\x00\x05{}' | ./blood-worker
blood failure: hope_blood_spike.FrameError ; exit 1
$ printf '\x00\x10\x00\x01' | ./blood-worker
blood failure: hope_blood_spike.FrameError ; exit 1
$ python3 -c 'import sys; b=b" "*1048577; sys.stdout.buffer.write(len(b).to_bytes(4,"big")+b)' | ./blood-worker
blood failure: std.sys.IoError ; exit 1
$ printf '%s' '{"value":7}' | perl -0777 -ne 'print pack("N",length($_)), $_' | ./blood-worker
blood failure: std.sys.Nonzero ; exit 1
$ printf '%s' '{"value":8}' | perl -0777 -ne 'print pack("N",length($_)), $_' | ./blood-worker
blood failure: std.sys.IoError ; exit 1
$ python3 - <<'PY'
import subprocess, time, struct
body = b'{"value":8}'
frame = struct.pack('>I', len(body)) + body
t = time.time()
p = subprocess.run(['./blood-worker'], input=frame, capture_output=True)
dt = time.time() - t
print(f"elapsed={dt:.3f}s exit={p.returncode} stdout={p.stdout!r} stderr={p.stderr.decode().strip()!r}")
PY
elapsed=0.005s exit=1 stdout=b'' stderr='blood failure: std.sys.IoError'
```

The 1 MiB case uses legal JSON followed by whitespace to reach exactly 1,048,576 body bytes.
The oversized case uses a 1,048,577-byte body. Worker only accepts one frame and reads until
EOF; it is not an incremental persistent-worker protocol.

Unix socket listener/client runs (`socket-probe` built from `socket_probe.blood`):

```text
$ rm -f /tmp/hope-blood-sock
$ ./socket-probe listen /tmp/hope-blood-sock & L=$!
$ for i in $(seq 1 100); do [ -S /tmp/hope-blood-sock ] && break; sleep 0.02; done
$ ls -l /tmp/hope-blood-sock
srwxr-xr-x 1 user wheel 0 Dec 26 22:50 /tmp/hope-blood-sock
$ ./socket-probe connect /tmp/hope-blood-sock
connect_exit=0
$ wait $L; echo listen_exit=$?
listen_exit=0
$ ls -l /tmp/hope-blood-sock
ls: cannot access '/tmp/hope-blood-sock': No such file or directory
$ ./socket-probe connect /tmp/hope-blood-sock
blood failure: std.os.Errno ; exit 1
$ ./socket-probe
blood failure: hope_blood_spike.socket_probe.ProbeError ; exit 1
```

External kill while blocked mid-frame:

```text
SIGTERM: returncode=-15 (shell wait status 143) stdout=b'' stderr=''
SIGKILL: returncode=-9 (shell wait status 137) stdout=b'' stderr=''
```

The harness sent `\x00\x00\x00\x64` plus `{"value":1` to the worker's stdin pipe,
waited 0.2 s while the worker was blocked reading the incomplete frame, then signalled
the worker. This proves external termination leaves no worker-side diagnostic output;
it does not prove internal crash recovery (there is no in-process recovery feature).

Rust comparison source is `core/blood/spike/rust_worker.rs`, compiled with
`rustc -O rust_worker.rs -o rust-worker`. The measurements are rough startup-only
observations, not a benchmark conclusion.

## Compiler issue observed

The first build attempt used unsupported string concatenation. Compiler output:

```text
[check] rejected invalid_operator: found `str`; `str` has no `+`: interpolate, "${a}${b}" or "${a}y", or append to an owned copy, `let s = a.clone(); s.push(b)` (hope_blood_spike.main) at main.blood:18:29 (expr 20)
  --> main.blood:18:29
   |
18 |     std.sys.Stdio.write_out(std.json.encode(response) + "\n")?
error: 1 definition(s) refused
```

Changing to interpolation built and ran successfully. A `blood map` command from the
repository root (instead of the spike package directory) also returned:

```text
error: no Blood workspace or package found in $HOME/lab/hope (no workspace.blood or package.blood); pass --db DIR to read a stored branch
```

A second build failure occurred when a test used `fail std.Malformed` directly:
`[check] rejected unsupported_type: struct std.Malformed needs { ... }: write fail std.Malformed { ... }`.
The test was changed to compute a boolean and `assert` it; `blood check` and
`blood test --engine native` then passed.

## Decision

**Usable only as an experimental policy worker.** A native Blood 0.0.23 executable,
framed single-request stdio with 4-byte big-endian length and 1 MiB cap, UTF-8/JSON
validation, a separate-process Unix-domain listener/client exchange, in-process
socketpair exchange, child launch, nonzero-child failure propagation, process timeout,
cancellation primitive, self-signal delivery/watcher, and external signal termination
all worked in the limited tests above; malformed and oversized inputs were rejected
with non-zero exits. Incremental or persistent IPC, Blood task concurrency, blocking-task
cancellation, TCP/inet sockets, internal crash recovery/coordinator restart, and
non-macOS platforms remain unverified. Binary-to-source commit provenance is not fully
established despite the pinned upstream v0.0.23 tag. Ship no production-readiness or
unsupported compatibility claims; retain Rust-owned IPC/process boundaries if the
system needs persistent or recoverable workers.
