use std::env;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_signal(_sig: i32) {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
}

#[cfg(target_os = "linux")]
mod sys {
    use std::os::raw::{c_int, c_uint, c_void};
    #[cfg(all(has_pipewire, target_os = "linux"))]
    use super::{ErrorKind, Ordering, STOP_REQUESTED};

    pub const F_SETPIPE_SZ: c_int = 1031;
    pub const MCL_CURRENT: c_int = 1;

    pub const SOL_SOCKET: c_int = 1;
    pub const SO_SNDBUF: c_int = 7;
    pub const SO_PRIORITY: c_int = 12;

    pub const IPPROTO_IP: c_int = 0;
    pub const IP_TOS: c_int = 1;
    /* DSCP EF (46) << 2: voice-class QoS on Wi-Fi/WMM and wired queues. */
    pub const DSCP_EF_TOS: c_int = 0xB8;

    pub const IPPROTO_IPV6: c_int = 41;
    pub const IPV6_TCLASS: c_int = 67;

    pub const IPPROTO_TCP: c_int = 6;
    pub const TCP_NODELAY: c_int = 1;
    pub const TCP_NOTSENT_LOWAT: c_int = 25;

    pub const SCHED_FIFO: c_int = 1;
    pub const SCHED_RR: c_int = 2;

    #[repr(C)]
    pub struct SchedParam {
        pub sched_priority: c_int,
    }

    pub const SIGINT: c_int = 2;
    pub const SIGTERM: c_int = 15;
    pub const SIGPIPE: c_int = 13;
    pub const SIG_IGN: usize = 1;

    #[repr(C)]
    pub struct SigAction {
        pub sa_handler: usize,
        pub sa_mask: [u64; 16],
        pub sa_flags: c_int,
        pub sa_restorer: *const c_void,
    }

    extern "C" {
        pub fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
        pub fn setsockopt(
            sockfd: c_int,
            level: c_int,
            optname: c_int,
            optval: *const c_void,
            optlen: c_uint,
        ) -> c_int;
        pub fn mlockall(flags: c_int) -> c_int;
        pub fn sched_getscheduler(pid: c_int) -> c_int;
        pub fn sched_setscheduler(pid: c_int, policy: c_int, param: *const SchedParam) -> c_int;
        pub fn sigaction(
            signum: c_int,
            act: *const SigAction,
            oldact: *mut SigAction,
        ) -> c_int;
    }

    pub fn install_signals(handler: extern "C" fn(c_int)) {
        unsafe {
            let sa = SigAction {
                sa_handler: handler as usize,
                sa_mask: [0; 16],
                sa_flags: 0, // no SA_RESTART so blocking reads/writes wake on SIGINT/SIGTERM
                sa_restorer: std::ptr::null(),
            };
            sigaction(SIGINT, &sa, std::ptr::null_mut());
            sigaction(SIGTERM, &sa, std::ptr::null_mut());

            let sa_ign = SigAction {
                sa_handler: SIG_IGN,
                sa_mask: [0; 16],
                sa_flags: 0,
                sa_restorer: std::ptr::null(),
            };
            sigaction(SIGPIPE, &sa_ign, std::ptr::null_mut());
        }
    }

    pub fn set_pipe_size(fd: c_int, bytes: c_int) -> bool {
        unsafe { fcntl(fd, F_SETPIPE_SZ, bytes) >= 0 }
    }

    pub fn set_sock_int(fd: c_int, level: c_int, opt: c_int, val: c_int) {
        unsafe {
            setsockopt(
                fd,
                level,
                opt,
                (&val as *const c_int).cast::<c_void>(),
                std::mem::size_of::<c_int>() as c_uint,
            );
        }
    }

    pub fn lock_memory() -> bool {
        unsafe { mlockall(MCL_CURRENT) == 0 }
    }

    pub fn is_realtime_scheduler() -> bool {
        let pol = unsafe { sched_getscheduler(0) };
        pol == SCHED_FIFO || pol == SCHED_RR
    }

    pub fn try_realtime(priority: c_int) -> bool {
        let param = SchedParam { sched_priority: priority };
        unsafe { sched_setscheduler(0, SCHED_FIFO, &param) == 0 }
    }

    #[cfg(all(has_pipewire, target_os = "linux"))]
    pub const EFD_CLOEXEC: c_int = 0o2000000;

    #[cfg(all(has_pipewire, target_os = "linux"))]
    extern "C" {
        pub fn eventfd(initval: c_uint, flags: c_int) -> c_int;
        pub fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
        pub fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
        pub fn close(fd: c_int) -> c_int;
    }

    #[cfg(all(has_pipewire, target_os = "linux"))]
    pub fn create_eventfd() -> std::io::Result<c_int> {
        let fd = unsafe { eventfd(0, EFD_CLOEXEC) };
        if fd < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(fd)
        }
    }

    #[cfg(all(has_pipewire, target_os = "linux"))]
    pub fn signal_eventfd(fd: c_int) {
        let value: u64 = 1;
        unsafe {
            write(fd, (&value as *const u64).cast::<c_void>(), std::mem::size_of::<u64>());
        }
    }

    #[cfg(all(has_pipewire, target_os = "linux"))]
    pub fn wait_eventfd(fd: c_int) -> std::io::Result<()> {
        let mut value: u64 = 0;
        loop {
            let res = unsafe {
                read(fd, (&mut value as *mut u64).cast::<c_void>(), std::mem::size_of::<u64>())
            };
            if res == std::mem::size_of::<u64>() as isize {
                return Ok(());
            }
            if res < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == ErrorKind::Interrupted {
                    if STOP_REQUESTED.load(Ordering::Relaxed) {
                        return Err(err);
                    }
                    continue;
                }
                return Err(err);
            }
            return Err(std::io::Error::new(ErrorKind::UnexpectedEof, "eventfd read"));
        }
    }

    #[cfg(all(has_pipewire, target_os = "linux"))]
    pub fn close_fd(fd: c_int) {
        unsafe {
            close(fd);
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod sys {
    use std::os::raw::c_int;
    pub fn install_signals(_handler: extern "C" fn(c_int)) {}
    pub fn set_pipe_size(_fd: c_int, _bytes: c_int) -> bool { false }
    pub fn set_sock_int(_fd: c_int, _level: c_int, _opt: c_int, _val: c_int) {}
    pub fn lock_memory() -> bool { false }
    pub fn is_realtime_scheduler() -> bool { false }
    pub fn try_realtime(_priority: c_int) -> bool { false }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Backend {
    Auto,
    PipeWire,
    Parec,
}

impl Backend {
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "auto" => Ok(Backend::Auto),
            "pipewire" => Ok(Backend::PipeWire),
            "parec" => Ok(Backend::Parec),
            _ => Err("--backend must be auto, pipewire or parec".to_string()),
        }
    }
}

struct Config {
    host: String,
    port: u16,
    usb: bool,
    source: String,
    backend: Backend,
    rate: u32,
    channels: u16,
    chunk_ms: u32,
    capture_latency_ms: u32,
    process_time_ms: u32,
    node_latency_frames: Option<u32>,
    resample_quality: Option<u32>,
    stats_interval: u64,
    reconnect: bool,
    reconnect_delay_ms: u64,
    quiet: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 8766,
            usb: false,
            source: "@DEFAULT_MONITOR@".to_string(),
            backend: Backend::Auto,
            rate: 48_000,
            channels: 2,
            chunk_ms: 2,
            capture_latency_ms: 2,
            process_time_ms: 2,
            node_latency_frames: None,
            resample_quality: None,
            stats_interval: 5,
            reconnect: false,
            reconnect_delay_ms: 1000,
            quiet: false,
        }
    }
}

fn print_usage() {
    eprintln!(
        "phonespeaker-sender (Rust ultra-low-latency Linux PipeWire/PulseAudio USB sender)\n\
         Options:\n\
         \x20 --host <ip>                  Target host (default: 127.0.0.1)\n\
         \x20 --port <port>                Target TCP port (default: 8766)\n\
         \x20 --usb                        Connect directly through usbmuxd (/var/run/usbmuxd)\n\
         \x20 --source <name>              Pulse/PipeWire source (default: @DEFAULT_MONITOR@)\n\
         \x20 --backend <auto|pipewire|parec> Capture backend (default: auto)\n\
         \x20 --rate <hz>                  Sample rate (default: 48000)\n\
         \x20 --channels <1|2>             Channel count (default: 2)\n\
         \x20 --chunk-ms <ms>              Packet size in ms (default: 2)\n\
         \x20 --capture-latency-ms <ms>    parec --latency-msec (default: 2)\n\
         \x20 --process-time-ms <ms>       parec --process-time-msec (default: 2)\n\
         \x20 --node-latency-frames <n>    PipeWire node.latency=<n>/<rate> & PIPEWIRE_LATENCY\n\
         \x20 --resample-quality <0..10>   PipeWire resample.quality property\n\
         \x20 --stats-interval <sec>       Stats print interval in sec, 0=off (default: 5)\n\
         \x20 --reconnect                  Auto-reconnect on disconnect\n\
         \x20 --reconnect-delay <ms>       Delay before reconnect in ms (default: 1000)\n\
         \x20 --quiet                      Suppress non-error output"
    );
}

fn parse_args() -> Result<Config, String> {
    let mut cfg = Config::default();
    let args: Vec<String> = env::args().collect();
    let mut i = 1;
    while i < args.len() {
        let flag = args[i].as_str();
        let next_val = |idx: &mut usize, name: &str| -> Result<String, String> {
            *idx += 1;
            if *idx >= args.len() {
                return Err(format!("Missing value for {name}"));
            }
            Ok(args[*idx].clone())
        };
        match flag {
            "-h" | "--help" => {
                print_usage();
                std::process::exit(0);
            }
            "--host" => cfg.host = next_val(&mut i, flag)?,
            "--port" => cfg.port = next_val(&mut i, flag)?.parse().map_err(|_| "Invalid --port")?,
            "--usb" => cfg.usb = true,
            "--source" => cfg.source = next_val(&mut i, flag)?,
            "--backend" => cfg.backend = Backend::parse(&next_val(&mut i, flag)?)?,
            "--rate" => cfg.rate = next_val(&mut i, flag)?.parse().map_err(|_| "Invalid --rate")?,
            "--channels" => cfg.channels = next_val(&mut i, flag)?.parse().map_err(|_| "Invalid --channels")?,
            "--chunk-ms" => cfg.chunk_ms = next_val(&mut i, flag)?.parse().map_err(|_| "Invalid --chunk-ms")?,
            "--capture-latency-ms" => cfg.capture_latency_ms = next_val(&mut i, flag)?.parse().map_err(|_| "Invalid --capture-latency-ms")?,
            "--process-time-ms" => cfg.process_time_ms = next_val(&mut i, flag)?.parse().map_err(|_| "Invalid --process-time-ms")?,
            "--node-latency-frames" => cfg.node_latency_frames = Some(next_val(&mut i, flag)?.parse().map_err(|_| "Invalid --node-latency-frames")?),
            "--resample-quality" => cfg.resample_quality = Some(next_val(&mut i, flag)?.parse().map_err(|_| "Invalid --resample-quality")?),
            "--stats-interval" => cfg.stats_interval = next_val(&mut i, flag)?.parse().map_err(|_| "Invalid --stats-interval")?,
            "--reconnect" => cfg.reconnect = true,
            "--reconnect-delay" => cfg.reconnect_delay_ms = next_val(&mut i, flag)?.parse().map_err(|_| "Invalid --reconnect-delay")?,
            "--quiet" => cfg.quiet = true,
            other => return Err(format!("Unknown argument: {other}")),
        }
        i += 1;
    }
    if !(8_000..=192_000).contains(&cfg.rate) {
        return Err("--rate must be between 8000 and 192000".to_string());
    }
    if cfg.channels != 1 && cfg.channels != 2 {
        return Err("--channels must be 1 or 2".to_string());
    }
    if cfg.chunk_ms == 0 || cfg.chunk_ms > 100 {
        return Err("--chunk-ms must be between 1 and 100".to_string());
    }
    if cfg.capture_latency_ms == 0 || cfg.capture_latency_ms > 1000 {
        return Err("--capture-latency-ms must be between 1 and 1000".to_string());
    }
    if cfg.process_time_ms == 0 || cfg.process_time_ms > 100 {
        return Err("--process-time-ms must be between 1 and 100".to_string());
    }
    Ok(cfg)
}

struct ChildGuard(Option<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn configure_tcp_socket(stream: &TcpStream, is_v6: bool, chunk_bytes: usize) {
    let _ = stream.set_nodelay(true);
    let fd = stream.as_raw_fd();
    #[cfg(target_os = "linux")]
    {
        let sndbuf = (((chunk_bytes * 4 + 4095) / 4096) * 4096).max(4096) as i32;
        sys::set_sock_int(fd, sys::IPPROTO_TCP, sys::TCP_NODELAY, 1);
        sys::set_sock_int(fd, sys::IPPROTO_TCP, sys::TCP_NOTSENT_LOWAT, (chunk_bytes.max(1) * 2) as i32);
        sys::set_sock_int(fd, sys::SOL_SOCKET, sys::SO_SNDBUF, sndbuf);
        sys::set_sock_int(fd, sys::SOL_SOCKET, sys::SO_PRIORITY, 6);
        if is_v6 {
            sys::set_sock_int(fd, sys::IPPROTO_IPV6, sys::IPV6_TCLASS, sys::DSCP_EF_TOS);
        } else {
            sys::set_sock_int(fd, sys::IPPROTO_IP, sys::IP_TOS, sys::DSCP_EF_TOS);
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (fd, is_v6, chunk_bytes);
    }
}

fn read_exact_interruptible<R: Read>(reader: &mut R, mut buf: &mut [u8]) -> io::Result<()> {
    while !buf.is_empty() {
        if STOP_REQUESTED.load(Ordering::Relaxed) {
            return Err(io::Error::new(ErrorKind::Interrupted, "stopped"));
        }
        match reader.read(buf) {
            Ok(0) => return Err(io::Error::new(ErrorKind::UnexpectedEof, "parec EOF")),
            Ok(n) => buf = &mut buf[n..],
            Err(e) if e.kind() == ErrorKind::Interrupted => {
                if STOP_REQUESTED.load(Ordering::Relaxed) {
                    return Err(e);
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn write_all_interruptible<W: Write>(writer: &mut W, mut buf: &[u8]) -> io::Result<()> {
    while !buf.is_empty() {
        if STOP_REQUESTED.load(Ordering::Relaxed) {
            return Err(io::Error::new(ErrorKind::Interrupted, "stopped"));
        }
        match writer.write(buf) {
            Ok(0) => return Err(io::Error::new(ErrorKind::WriteZero, "socket write zero")),
            Ok(n) => buf = &buf[n..],
            Err(e) if e.kind() == ErrorKind::Interrupted => {
                if STOP_REQUESTED.load(Ordering::Relaxed) {
                    return Err(e);
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn send_format_packet<W: Write>(stream: &mut W, rate: u32, channels: u16) -> io::Result<()> {
    let json = format!("{{\"rate\":{rate},\"ch\":{channels}}}");
    let json_bytes = json.as_bytes();
    let msg_len = (1 + json_bytes.len()) as u32;
    let mut pkt = Vec::with_capacity(4 + msg_len as usize);
    pkt.extend_from_slice(&msg_len.to_be_bytes());
    pkt.push(1);
    pkt.extend_from_slice(json_bytes);
    write_all_interruptible(stream, &pkt)
}

fn spawn_parec(cfg: &Config, chunk_bytes: usize, frames_per_chunk: usize) -> io::Result<(ChildGuard, std::process::ChildStdout)> {
    let mut cmd = Command::new("parec");
    cmd.arg("--raw")
        .arg("--format=s16le")
        .arg(format!("--rate={}", cfg.rate))
        .arg(format!("--channels={}", cfg.channels))
        .arg(format!("--device={}", cfg.source))
        .arg(format!("--latency-msec={}", cfg.capture_latency_ms))
        .arg(format!("--process-time-msec={}", cfg.process_time_ms))
        .arg("--property=media.role=music")
        .env("PULSE_LATENCY_MSEC", cfg.capture_latency_ms.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(if cfg.quiet { Stdio::null() } else { Stdio::inherit() });

    let latency_frames = cfg.node_latency_frames.unwrap_or(frames_per_chunk.max(1) as u32);
    let ratio = format!("{latency_frames}/{}", cfg.rate);
    cmd.arg(format!("--property=node.latency={ratio}"));
    cmd.env("PIPEWIRE_LATENCY", ratio);
    if let Some(q) = cfg.resample_quality {
        cmd.arg(format!("--property=resample.quality={q}"));
    }

    let mut child = cmd.spawn()?;
    let stdout = child.stdout.take().ok_or_else(|| {
        io::Error::new(ErrorKind::Other, "Failed to capture parec stdout")
    })?;

    // Shrink kernel pipe buffer from 64 KiB (~341ms) to 4-8 KiB (~21-42ms)
    let target_pipe = ((chunk_bytes * 2 + 4095) / 4096) * 4096;
    let pipe_sz = target_pipe.max(4096) as i32;
    let pipe_ok = sys::set_pipe_size(stdout.as_raw_fd(), pipe_sz);
    if !cfg.quiet && pipe_ok {
        eprintln!("[pipe] F_SETPIPE_SZ={} bytes", pipe_sz);
    }

    Ok((ChildGuard(Some(child)), stdout))
}

fn calc_chunk(cfg: &Config) -> (usize, usize) {
    let frames_per_chunk = (cfg.rate as usize * cfg.chunk_ms as usize) / 1000;
    let frame_bytes = cfg.channels as usize * 2;
    let chunk_bytes = frames_per_chunk.max(1) * frame_bytes;
    (frames_per_chunk, chunk_bytes)
}

fn run_session(cfg: &Config, addr: SocketAddr) -> io::Result<()> {
    let (frames_per_chunk, chunk_bytes) = calc_chunk(cfg);
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3))?;
    configure_tcp_socket(&stream, addr.is_ipv6(), chunk_bytes);
    run_session_stream(cfg, &mut stream, &addr.to_string(), frames_per_chunk, chunk_bytes)
}

#[cfg(all(has_pipewire, target_os = "linux"))]
mod native {
    use super::*;
    use std::cell::UnsafeCell;
    use std::ffi::{CStr, CString};
    use std::os::raw::{c_char, c_int, c_void};
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    struct ByteRing {
        buf: UnsafeCell<Box<[u8]>>,
        cap: usize,
        mask: usize,
        write_pos: AtomicU64,
        read_pos: AtomicU64,
        dropped_bytes: AtomicU64,
    }

    unsafe impl Sync for ByteRing {}

    impl ByteRing {
        fn new(min_bytes: usize) -> Self {
            let cap = min_bytes.max(4096).next_power_of_two();
            Self {
                buf: UnsafeCell::new(vec![0u8; cap].into_boxed_slice()),
                cap,
                mask: cap - 1,
                write_pos: AtomicU64::new(0),
                read_pos: AtomicU64::new(0),
                dropped_bytes: AtomicU64::new(0),
            }
        }

        fn available(&self) -> usize {
            let wp = self.write_pos.load(Ordering::Acquire);
            let rp = self.read_pos.load(Ordering::Relaxed);
            wp.saturating_sub(rp) as usize
        }

        fn push(&self, data: &[u8]) -> bool {
            if data.is_empty() {
                return true;
            }
            let wp = self.write_pos.load(Ordering::Relaxed);
            let rp = self.read_pos.load(Ordering::Acquire);
            let used = wp.saturating_sub(rp) as usize;
            let free = self.cap.saturating_sub(used);
            if data.len() > free {
                self.dropped_bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
                return false;
            }
            let start = (wp as usize) & self.mask;
            let first = data.len().min(self.cap - start);
            unsafe {
                let base = (*self.buf.get()).as_mut_ptr();
                ptr::copy_nonoverlapping(data.as_ptr(), base.add(start), first);
                if first < data.len() {
                    ptr::copy_nonoverlapping(data.as_ptr().add(first), base, data.len() - first);
                }
            }
            self.write_pos.store(wp + data.len() as u64, Ordering::Release);
            true
        }

        fn consume_into(&self, out: &mut [u8]) -> bool {
            if self.available() < out.len() {
                return false;
            }
            let rp = self.read_pos.load(Ordering::Relaxed);
            let start = (rp as usize) & self.mask;
            let first = out.len().min(self.cap - start);
            unsafe {
                let base = (*self.buf.get()).as_ptr();
                ptr::copy_nonoverlapping(base.add(start), out.as_mut_ptr(), first);
                if first < out.len() {
                    ptr::copy_nonoverlapping(base, out.as_mut_ptr().add(first), out.len() - first);
                }
            }
            self.read_pos.store(rp + out.len() as u64, Ordering::Release);
            true
        }

        fn skip(&self, bytes: usize) -> bool {
            if self.available() < bytes {
                return false;
            }
            let rp = self.read_pos.load(Ordering::Relaxed);
            self.read_pos.store(rp + bytes as u64, Ordering::Release);
            true
        }
    }

    struct NativeShared {
        ring: ByteRing,
        event_fd: c_int,
        failed: AtomicBool,
    }

    impl NativeShared {
        fn new(chunk_bytes: usize) -> io::Result<Self> {
            let event_fd = sys::create_eventfd()?;
            let cap = chunk_bytes.saturating_mul(16).max(4096);
            Ok(Self {
                ring: ByteRing::new(cap),
                event_fd,
                failed: AtomicBool::new(false),
            })
        }

        fn signal(&self) {
            sys::signal_eventfd(self.event_fd);
        }

        extern "C" fn on_data(user: *mut c_void, data: *const u8, len: usize) {
            if data.is_null() || len == 0 {
                return;
            }
            let shared = unsafe { &*(user as *const NativeShared) };
            let slice = unsafe { std::slice::from_raw_parts(data, len) };
            let _ = shared.ring.push(slice);
            shared.signal();
        }

        extern "C" fn on_event(user: *mut c_void, code: c_int) {
            if code == 0 {
                return;
            }
            let shared = unsafe { &*(user as *const NativeShared) };
            shared.failed.store(true, Ordering::Release);
            shared.signal();
        }
    }

    impl Drop for NativeShared {
        fn drop(&mut self) {
            sys::close_fd(self.event_fd);
        }
    }

    extern "C" {
        fn psr_pw_capture_start(
            rate: c_int,
            channels: c_int,
            latency_frames: c_int,
            target: *const c_char,
            capture_sink: c_int,
            resample_quality: c_int,
            data_cb: extern "C" fn(*mut c_void, *const u8, usize),
            event_cb: extern "C" fn(*mut c_void, c_int),
            user: *mut c_void,
            errbuf: *mut c_char,
            errlen: usize,
        ) -> *mut c_void;
        fn psr_pw_capture_stop(handle: *mut c_void);
    }

    pub struct NativeSession {
        handle: *mut c_void,
        shared: Box<NativeShared>,
    }

    impl NativeSession {
        pub fn start(
            cfg: &Config,
            frames_per_chunk: usize,
            chunk_bytes: usize,
        ) -> io::Result<Self> {
            let shared = Box::new(NativeShared::new(chunk_bytes)?);
            let (target, capture_sink) = match cfg.source.as_str() {
                "@DEFAULT_MONITOR@" | "@DEFAULT_SINK@" | "" => (None, true),
                "@DEFAULT_SOURCE@" => (None, false),
                other => (Some(other), false),
            };
            let target_c = match target {
                Some(name) => Some(CString::new(name).map_err(|_| {
                    io::Error::new(ErrorKind::InvalidInput, "source name contains NUL")
                })?),
                None => None,
            };
            let latency = cfg
                .node_latency_frames
                .unwrap_or(frames_per_chunk.max(1) as u32) as c_int;
            let quality = cfg.resample_quality.map(|q| q as c_int).unwrap_or(-1);
            let mut errbuf = [0 as c_char; 256];
            let user = (&*shared as *const NativeShared as *mut NativeShared) as *mut c_void;
            let handle = unsafe {
                psr_pw_capture_start(
                    cfg.rate as c_int,
                    cfg.channels as c_int,
                    latency,
                    target_c.as_ref().map_or(ptr::null(), |s| s.as_ptr()),
                    if capture_sink { 1 } else { 0 },
                    quality,
                    NativeShared::on_data,
                    NativeShared::on_event,
                    user,
                    errbuf.as_mut_ptr(),
                    errbuf.len(),
                )
            };
            if handle.is_null() {
                let msg = unsafe { CStr::from_ptr(errbuf.as_ptr()) }
                    .to_string_lossy()
                    .into_owned();
                return Err(io::Error::new(
                    ErrorKind::Other,
                    if msg.is_empty() {
                        "PipeWire capture failed".to_string()
                    } else {
                        msg
                    },
                ));
            }
            Ok(Self { handle, shared })
        }

        fn crossfade_tail(from: &[u8], to: &mut [u8], frames: usize, channels: usize) {
            for i in 0..frames * channels {
                let j = i * 2;
                let a = i16::from_le_bytes([from[j], from[j + 1]]) as f32;
                let b = i16::from_le_bytes([to[j], to[j + 1]]) as f32;
                let g = ((i / channels) + 1) as f32 / frames as f32;
                let v = (a + (b - a) * g).round().clamp(-32768.0, 32767.0) as i16;
                let bytes = v.to_le_bytes();
                to[j] = bytes[0];
                to[j + 1] = bytes[1];
            }
        }

        pub fn run<W: Write>(
            &mut self,
            cfg: &Config,
            stream: &mut W,
            target_desc: &str,
            frames_per_chunk: usize,
            chunk_bytes: usize,
        ) -> io::Result<()> {
            send_format_packet(stream, cfg.rate, cfg.channels)?;
            let latency = cfg
                .node_latency_frames
                .unwrap_or(frames_per_chunk.max(1) as u32);
            if !cfg.quiet {
                eprintln!(
                    "[connected] {} | {} Hz {} ch | chunk={} ms ({} B) | capture=pipewire | node_latency={}/{}",
                    target_desc, cfg.rate, cfg.channels, cfg.chunk_ms, chunk_bytes, latency, cfg.rate
                );
            }

            let pkt_len = (1 + chunk_bytes) as u32;
            let mut frame_buf = vec![0u8; 5 + chunk_bytes];
            frame_buf[0..4].copy_from_slice(&pkt_len.to_be_bytes());
            frame_buf[4] = 2;

            let channels = cfg.channels as usize;
            let tail_frames = 64usize.min(frames_per_chunk.max(1));
            let tail_bytes = tail_frames * channels * 2;
            let mut prev_tail = vec![0u8; tail_bytes];
            let mut have_prev = false;
            let max_backlog = chunk_bytes.saturating_mul(8);

            let mut packets: u64 = 0;
            let mut bytes_sent: u64 = 0;
            let mut dropped_chunks: u64 = 0;
            let mut last_stats = Instant::now();
            let stats_dur = Duration::from_secs(cfg.stats_interval);

            while !STOP_REQUESTED.load(Ordering::Relaxed) {
                if self.shared.failed.load(Ordering::Acquire) {
                    return Err(io::Error::new(
                        ErrorKind::ConnectionAborted,
                        "PipeWire capture stream ended",
                    ));
                }

                let avail = self.shared.ring.available();
                if avail < chunk_bytes {
                    match sys::wait_eventfd(self.shared.event_fd) {
                        Ok(()) => continue,
                        Err(e) if e.kind() == ErrorKind::Interrupted => {
                            if STOP_REQUESTED.load(Ordering::Relaxed) {
                                break;
                            }
                            continue;
                        }
                        Err(e) => return Err(e),
                    }
                }

                let mut did_drop = false;
                if avail > max_backlog {
                    let total_chunks = avail / chunk_bytes;
                    let drop_chunks = total_chunks.saturating_sub(1);
                    if drop_chunks > 0 {
                        if self.shared.ring.skip(drop_chunks * chunk_bytes) {
                            dropped_chunks += drop_chunks as u64;
                            did_drop = true;
                        }
                    }
                }

                if !self.shared.ring.consume_into(&mut frame_buf[5..]) {
                    continue;
                }

                if did_drop && have_prev {
                    Self::crossfade_tail(
                        &prev_tail,
                        &mut frame_buf[5..5 + tail_bytes],
                        tail_frames,
                        channels,
                    );
                }
                let end = 5 + chunk_bytes;
                prev_tail.copy_from_slice(&frame_buf[end - tail_bytes..end]);
                have_prev = true;

                write_all_interruptible(stream, &frame_buf)?;
                packets += 1;
                bytes_sent += chunk_bytes as u64;

                if !cfg.quiet && cfg.stats_interval > 0 && last_stats.elapsed() >= stats_dur {
                    let elapsed = last_stats.elapsed().as_secs_f64();
                    let kbps = ((bytes_sent as f64) * 8.0 / 1000.0) / elapsed;
                    eprintln!(
                        "[stats] pkts={} | {:.1} kbps | drops={}",
                        packets, kbps, dropped_chunks
                    );
                    bytes_sent = 0;
                    last_stats = Instant::now();
                }
            }
            Ok(())
        }
    }

    impl Drop for NativeSession {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                unsafe { psr_pw_capture_stop(self.handle) };
                self.handle = ptr::null_mut();
            }
            let _ = &self.shared;
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn byte_ring_wraps_and_preserves_order() {
            let ring = ByteRing::new(4096);
            let first: Vec<u8> = (0..2000).map(|i| (i % 251) as u8).collect();
            assert!(ring.push(&first));
            let mut head = vec![0u8; 1800];
            assert!(ring.consume_into(&mut head));
            assert_eq!(head, first[..1800]);
            let second: Vec<u8> = (0..3000).map(|i| ((i * 7) % 251) as u8).collect();
            assert!(ring.push(&second));
            let mut body = vec![0u8; 3200];
            assert!(ring.consume_into(&mut body));
            assert_eq!(&body[..200], &first[1800..]);
            assert_eq!(&body[200..], &second[..3000]);
        }

        #[test]
        fn byte_ring_backlog_trim_keeps_newest_chunk() {
            let ring = ByteRing::new(4096);
            for chunk in 0..8u8 {
                let data = vec![chunk; 384];
                assert!(ring.push(&data));
            }
            assert_eq!(ring.available(), 8 * 384);
            assert!(ring.skip(7 * 384));
            let mut last = vec![0u8; 384];
            assert!(ring.consume_into(&mut last));
            assert_eq!(last, vec![7u8; 384]);
            assert_eq!(ring.available(), 0);
        }

        #[test]
        fn crossfade_reaches_new_tail_without_jump() {
            let from = [1000i16, 1000, 1000, 1000];
            let mut from_bytes = Vec::new();
            for sample in from {
                from_bytes.extend_from_slice(&sample.to_le_bytes());
            }
            let to = [3000i16, 3000, 3000, 3000];
            let mut to_bytes = Vec::new();
            for sample in to {
                to_bytes.extend_from_slice(&sample.to_le_bytes());
            }
            NativeSession::crossfade_tail(&from_bytes, &mut to_bytes, 4, 1);
            let out: Vec<i16> = to_bytes
                .chunks_exact(2)
                .map(|b| i16::from_le_bytes([b[0], b[1]]))
                .collect();
            assert_eq!(out, vec![1500, 2000, 2500, 3000]);
        }
    }
}

#[cfg(not(all(has_pipewire, target_os = "linux")))]
mod native {
    use super::*;

    pub struct NativeSession;

    impl NativeSession {
        pub fn start(
            _cfg: &Config,
            _frames_per_chunk: usize,
            _chunk_bytes: usize,
        ) -> io::Result<Self> {
            Err(io::Error::new(
                ErrorKind::Unsupported,
                "native PipeWire capture support was not built",
            ))
        }

        pub fn run<W: Write>(
            &mut self,
            _cfg: &Config,
            _stream: &mut W,
            _target_desc: &str,
            _frames_per_chunk: usize,
            _chunk_bytes: usize,
        ) -> io::Result<()> {
            unreachable!()
        }
    }
}

fn run_session_stream<W: Write>(
    cfg: &Config,
    stream: &mut W,
    target_desc: &str,
    frames_per_chunk: usize,
    chunk_bytes: usize,
) -> io::Result<()> {
    if cfg.backend != Backend::Parec {
        match native::NativeSession::start(cfg, frames_per_chunk, chunk_bytes) {
            Ok(mut session) => {
                let result = session.run(cfg, stream, target_desc, frames_per_chunk, chunk_bytes);
                drop(session);
                return result;
            }
            Err(e) => {
                if cfg.backend == Backend::PipeWire {
                    return Err(e);
                }
                if !cfg.quiet {
                    eprintln!(
                        "[capture] native PipeWire unavailable ({e}); falling back to parec"
                    );
                }
            }
        }
    }
    run_parec_session_stream(cfg, stream, target_desc, frames_per_chunk, chunk_bytes)
}

fn run_parec_session_stream<W: Write>(
    cfg: &Config,
    stream: &mut W,
    target_desc: &str,
    frames_per_chunk: usize,
    chunk_bytes: usize,
) -> io::Result<()> {
    send_format_packet(stream, cfg.rate, cfg.channels)?;

    let (_guard, mut stdout) = spawn_parec(cfg, chunk_bytes, frames_per_chunk)?;

    if !cfg.quiet {
        eprintln!(
            "[connected] {} | {} Hz {} ch | chunk={} ms ({} B) | capture=parec | capture_lat={} ms",
            target_desc, cfg.rate, cfg.channels, cfg.chunk_ms, chunk_bytes, cfg.capture_latency_ms
        );
    }

    // Single pre-allocated packet buffer: [4B BE len][1B type=2][chunk_bytes PCM]
    let pkt_len = (1 + chunk_bytes) as u32;
    let mut frame_buf = vec![0u8; 5 + chunk_bytes];
    frame_buf[0..4].copy_from_slice(&pkt_len.to_be_bytes());
    frame_buf[4] = 2;

    let mut packets: u64 = 0;
    let mut bytes_sent: u64 = 0;
    let mut last_stats = Instant::now();
    let stats_dur = Duration::from_secs(cfg.stats_interval);

    while !STOP_REQUESTED.load(Ordering::Relaxed) {
        read_exact_interruptible(&mut stdout, &mut frame_buf[5..])?;
        write_all_interruptible(stream, &frame_buf)?;

        packets += 1;
        bytes_sent += chunk_bytes as u64;

        if !cfg.quiet && cfg.stats_interval > 0 && last_stats.elapsed() >= stats_dur {
            let elapsed = last_stats.elapsed().as_secs_f64();
            let kbps = ((bytes_sent as f64) * 8.0 / 1000.0) / elapsed;
            eprintln!("[stats] pkts={} | {:.1} kbps", packets, kbps);
            bytes_sent = 0;
            last_stats = Instant::now();
        }
    }

    Ok(())
}

/* ---------- Direct usbmuxd transport (no iproxy hop) ---------- */

#[derive(Debug, Clone)]
enum PlistValue {
    Dict(Vec<(String, PlistValue)>),
    Array(Vec<PlistValue>),
    String(String),
    Integer(i64),
    Bool,
    Other,
}

impl PlistValue {
    fn get(&self, key: &str) -> Option<&PlistValue> {
        match self {
            PlistValue::Dict(items) => items.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    fn as_i64(&self) -> Option<i64> {
        match self {
            PlistValue::Integer(v) => Some(*v),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            PlistValue::String(v) => Some(v),
            _ => None,
        }
    }
}

struct PlistParser<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> PlistParser<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn trim_ws(&mut self) {
        while self.pos < self.data.len() && self.data[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn starts_with(&self, needle: &[u8]) -> bool {
        self.data[self.pos..].starts_with(needle)
    }

    fn skip_until(&mut self, needle: &[u8]) {
        if let Some(off) = self.data[self.pos..].windows(needle.len()).position(|w| w == needle) {
            self.pos += off + needle.len();
        } else {
            self.pos = self.data.len();
        }
    }

    fn skip_prolog(&mut self) {
        loop {
            self.trim_ws();
            if self.starts_with(b"<?") {
                self.skip_until(b"?>");
            } else if self.starts_with(b"<!--") {
                self.skip_until(b"-->");
            } else if self.starts_with(b"<!") {
                let mut depth = 0usize;
                while self.pos < self.data.len() {
                    match self.data[self.pos] {
                        b'[' => depth += 1,
                        b']' => depth = depth.saturating_sub(1),
                        b'>' if depth == 0 => {
                            self.pos += 1;
                            break;
                        }
                        _ => {}
                    }
                    self.pos += 1;
                }
            } else {
                break;
            }
        }
    }

    fn parse_top(&mut self) -> Option<PlistValue> {
        self.skip_prolog();
        if self.starts_with(b"<plist") {
            if let Some(gt) = self.data[self.pos..].iter().position(|&b| b == b'>') {
                self.pos += gt + 1;
            }
        }
        self.parse_value()
    }

    fn parse_text_until(&mut self, close: &[u8]) -> String {
        let start = self.pos;
        if let Some(off) = self.data[self.pos..].windows(close.len()).position(|w| w == close) {
            self.pos += off;
            let end = self.pos;
            self.pos += close.len();
            String::from_utf8_lossy(&self.data[start..end]).trim().to_string()
        } else {
            self.pos = self.data.len();
            String::new()
        }
    }

    fn parse_value(&mut self) -> Option<PlistValue> {
        loop {
            self.trim_ws();
            if self.starts_with(b"<!--") {
                self.skip_until(b"-->");
                continue;
            }
            break;
        }
        if self.pos >= self.data.len() || !self.starts_with(b"<") {
            return None;
        }
        let tag_start = self.pos;
        let gt = self.data[self.pos..].iter().position(|&b| b == b'>')?;
        let tag_end = self.pos + gt;
        let raw_tag = String::from_utf8_lossy(&self.data[tag_start + 1..tag_end]).trim().to_string();
        let self_closing = raw_tag.ends_with('/');
        let tag = raw_tag.trim_end_matches('/').trim().to_string();
        self.pos = tag_end + 1;

        match tag.as_str() {
            "dict" => {
                if self_closing {
                    return Some(PlistValue::Dict(Vec::new()));
                }
                let mut items = Vec::new();
                loop {
                    self.trim_ws();
                    if self.starts_with(b"</dict>") {
                        self.pos += b"</dict>".len();
                        break;
                    }
                    if !self.starts_with(b"<key>") {
                        if self.starts_with(b"</plist>") || self.pos >= self.data.len() {
                            break;
                        }
                        // Skip unexpected tokens defensively.
                        if self.starts_with(b"<!--") {
                            self.skip_until(b"-->");
                            continue;
                        }
                        return None;
                    }
                    self.pos += b"<key>".len();
                    let key = self.parse_text_until(b"</key>");
                    let value = self.parse_value()?;
                    items.push((key, value));
                }
                Some(PlistValue::Dict(items))
            }
            "array" => {
                if self_closing {
                    return Some(PlistValue::Array(Vec::new()));
                }
                let mut items = Vec::new();
                loop {
                    self.trim_ws();
                    if self.starts_with(b"</array>") {
                        self.pos += b"</array>".len();
                        break;
                    }
                    match self.parse_value() {
                        Some(v) => items.push(v),
                        None => break,
                    }
                }
                Some(PlistValue::Array(items))
            }
            "string" => {
                if self_closing {
                    Some(PlistValue::String(String::new()))
                } else {
                    Some(PlistValue::String(self.parse_text_until(b"</string>")))
                }
            }
            "integer" => {
                if self_closing {
                    return Some(PlistValue::Other);
                }
                let text = self.parse_text_until(b"</integer>");
                text.parse::<i64>().ok().map(PlistValue::Integer).or(Some(PlistValue::Other))
            }
            "true" => Some(PlistValue::Bool),
            "false" => Some(PlistValue::Bool),
            "data" => {
                if !self_closing {
                    self.skip_until(b"</data>");
                }
                Some(PlistValue::Other)
            }
            "real" => {
                if !self_closing {
                    self.skip_until(b"</real>");
                }
                Some(PlistValue::Other)
            }
            t if t.starts_with('/') || t.ends_with('/') => None,
            _ => {
                self.skip_until(b"</");
                self.skip_until(b">");
                Some(PlistValue::Other)
            }
        }
    }
}

fn parse_plist(data: &[u8]) -> Option<PlistValue> {
    PlistParser::new(data).parse_top()
}

fn mux_send_plist(stream: &mut UnixStream, tag: u32, body: &str) -> io::Result<()> {
    let bytes = body.as_bytes();
    let total = (16 + bytes.len()) as u32;
    let mut header = [0u8; 16];
    header[0..4].copy_from_slice(&total.to_le_bytes());
    header[4..8].copy_from_slice(&1u32.to_le_bytes());
    header[8..12].copy_from_slice(&8u32.to_le_bytes());
    header[12..16].copy_from_slice(&tag.to_le_bytes());
    stream.write_all(&header)?;
    stream.write_all(bytes)
}

fn read_exact_raw(stream: &mut UnixStream, buf: &mut [u8]) -> io::Result<()> {
    let mut filled = 0;
    while filled < buf.len() {
        match stream.read(&mut buf[filled..]) {
            Ok(0) => return Err(io::Error::new(ErrorKind::UnexpectedEof, "usbmux EOF")),
            Ok(n) => filled += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => {
                if STOP_REQUESTED.load(Ordering::Relaxed) {
                    return Err(e);
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn mux_recv_plist(stream: &mut UnixStream) -> io::Result<PlistValue> {
    let mut header = [0u8; 16];
    read_exact_raw(stream, &mut header)?;
    let len = u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
    if !(16..=(1 << 20)).contains(&len) {
        return Err(io::Error::new(ErrorKind::InvalidData, "bad usbmux reply length"));
    }
    let mut body = vec![0u8; len - 16];
    read_exact_raw(stream, &mut body)?;
    parse_plist(&body).ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "bad usbmux plist"))
}

fn usbmux_list_request() -> String {
    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
     <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
     <plist version=\"1.0\"><dict>\
     <key>MessageType</key><string>ListDevices</string>\
     <key>ClientVersionString</key><string>phonespeaker-sender</string>\
     <key>ProgName</key><string>phonespeaker-sender</string>\
     <key>kLibUSBMuxVersion</key><integer>3</integer>\
     </dict></plist>\n".to_string()
}

fn usbmux_connect_request(device_id: i64, port: u16) -> String {
    let port_be = port.swap_bytes();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\"><dict>\
         <key>MessageType</key><string>Connect</string>\
         <key>ClientVersionString</key><string>phonespeaker-sender</string>\
         <key>ProgName</key><string>phonespeaker-sender</string>\
         <key>kLibUSBMuxVersion</key><integer>3</integer>\
         <key>DeviceID</key><integer>{device_id}</integer>\
         <key>PortNumber</key><integer>{port_be}</integer>\
         </dict></plist>\n"
    )
}

fn connect_usbmux(port: u16) -> io::Result<UnixStream> {
    let (mut list, socket_path) = match UnixStream::connect("/var/run/usbmuxd") {
        Ok(s) => (s, "/var/run/usbmuxd"),
        Err(_) => (UnixStream::connect("/run/usbmuxd")?, "/run/usbmuxd"),
    };
    list.set_read_timeout(Some(Duration::from_secs(3)))?;
    list.set_write_timeout(Some(Duration::from_secs(3)))?;
    mux_send_plist(&mut list, 1, &usbmux_list_request())?;
    let reply = mux_recv_plist(&mut list)?;
    let mut device_id: Option<i64> = None;
    if let Some(devices) = reply.get("DeviceList") {
        if let PlistValue::Array(items) = devices {
            for item in items {
                let props = match item.get("Properties") {
                    Some(p) => p,
                    None => continue,
                };
                let is_usb = props.get("ConnectionType").and_then(|v| v.as_str()) == Some("USB");
                if is_usb {
                    if let Some(id) = props.get("DeviceID").and_then(|v| v.as_i64()) {
                        device_id = Some(id);
                        break;
                    }
                }
            }
        }
    }
    let device_id = device_id.ok_or_else(|| {
        io::Error::new(ErrorKind::NotFound, "no USB iPhone found in usbmuxd")
    })?;
    drop(list);

    let mut stream = UnixStream::connect(socket_path)?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.set_write_timeout(Some(Duration::from_secs(3)))?;
    mux_send_plist(&mut stream, 2, &usbmux_connect_request(device_id, port))?;
    let reply = mux_recv_plist(&mut stream)?;
    let code = reply.get("Number").and_then(|v| v.as_i64()).unwrap_or(-1);
    if code != 0 {
        return Err(io::Error::new(
            ErrorKind::ConnectionRefused,
            format!("usbmuxd Connect refused (code {code})"),
        ));
    }
    stream.set_read_timeout(None)?;
    stream.set_write_timeout(None)?;
    Ok(stream)
}

fn run_usb_session(cfg: &Config) -> io::Result<()> {
    let (frames_per_chunk, chunk_bytes) = calc_chunk(cfg);
    let mut stream = connect_usbmux(cfg.port)?;
    #[cfg(target_os = "linux")]
    {
        let sndbuf = (((chunk_bytes * 4 + 4095) / 4096) * 4096).max(4096) as i32;
        sys::set_sock_int(stream.as_raw_fd(), sys::SOL_SOCKET, sys::SO_SNDBUF, sndbuf);
    }
    run_session_stream(
        cfg,
        &mut stream,
        &format!("usbmuxd USB :{}", cfg.port),
        frames_per_chunk,
        chunk_bytes,
    )
}
fn main() {
    let cfg = match parse_args() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Error: {e}");
            std::process::exit(2);
        }
    };

    sys::install_signals(handle_signal);

    let mem_locked = sys::lock_memory();
    let _ = sys::try_realtime(80);
    let rt_sched = sys::is_realtime_scheduler();
    if !cfg.quiet {
        eprintln!(
            "[init] mlockall={} | realtime_sched={}",
            mem_locked, rt_sched
        );
    }

    let target = format!("{}:{}", cfg.host, cfg.port);
    loop {
        if STOP_REQUESTED.load(Ordering::Relaxed) {
            break;
        }
        if cfg.usb {
            match run_usb_session(&cfg) {
                Ok(()) => break,
                Err(e) => {
                    if STOP_REQUESTED.load(Ordering::Relaxed) {
                        break;
                    }
                    if !cfg.quiet {
                        eprintln!("[disconnect] {e}");
                    }
                    if !cfg.reconnect {
                        std::process::exit(1);
                    }
                    thread::sleep(Duration::from_millis(cfg.reconnect_delay_ms));
                }
            }
            continue;
        }

        let addr = match target.to_socket_addrs() {
            Ok(mut it) => match it.next() {
                Some(a) => a,
                None => {
                    eprintln!("Error: unable to resolve {target}");
                    if !cfg.reconnect {
                        std::process::exit(1);
                    }
                    thread::sleep(Duration::from_millis(cfg.reconnect_delay_ms));
                    continue;
                }
            },
            Err(e) => {
                eprintln!("Resolve error: {e}");
                if !cfg.reconnect {
                    std::process::exit(1);
                }
                thread::sleep(Duration::from_millis(cfg.reconnect_delay_ms));
                continue;
            }
        };

        match run_session(&cfg, addr) {
            Ok(()) => break,
            Err(e) => {
                if STOP_REQUESTED.load(Ordering::Relaxed) {
                    break;
                }
                if !cfg.quiet {
                    eprintln!("[disconnect] {e}");
                }
                if !cfg.reconnect {
                    std::process::exit(1);
                }
                thread::sleep(Duration::from_millis(cfg.reconnect_delay_ms));
            }
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_usbmux_device_list() {
        let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>DeviceList</key>
    <array>
        <dict>
            <key>MessageType</key><string>Attached</string>
            <key>Properties</key>
            <dict>
                <key>ConnectionType</key><string>USB</string>
                <key>DeviceID</key><integer>7</integer>
                <key>SerialNumber</key><string>abc</string>
            </dict>
        </dict>
        <dict>
            <key>Properties</key>
            <dict>
                <key>ConnectionType</key><string>Network</string>
                <key>DeviceID</key><integer>9</integer>
            </dict>
        </dict>
    </array>
</dict>
</plist>"#;
        let root = parse_plist(xml).expect("plist parses");
        let devices = root.get("DeviceList").expect("DeviceList");
        match devices {
            PlistValue::Array(items) => {
                assert_eq!(items.len(), 2);
                let props = items[0].get("Properties").unwrap();
                assert_eq!(props.get("ConnectionType").unwrap().as_str(), Some("USB"));
                assert_eq!(props.get("DeviceID").unwrap().as_i64(), Some(7));
            }
            _ => panic!("expected array"),
        }
    }

    #[test]
    fn usbmux_connect_uses_network_byte_order() {
        let req = usbmux_connect_request(7, 8766);
        assert!(req.contains("<key>DeviceID</key><integer>7</integer>"));
        assert!(req.contains("<key>PortNumber</key><integer>15906</integer>"));
    }

    #[test]
    fn default_chunk_is_two_ms_stereo_s16() {
        let cfg = Config::default();
        let (frames, bytes) = calc_chunk(&cfg);
        assert_eq!(frames, 96);
        assert_eq!(bytes, 384);
        assert_eq!(cfg.backend, Backend::Auto);
    }

    #[test]
    fn parses_capture_backend() {
        assert_eq!(Backend::parse("auto").unwrap(), Backend::Auto);
        assert_eq!(Backend::parse("pipewire").unwrap(), Backend::PipeWire);
        assert_eq!(Backend::parse("parec").unwrap(), Backend::Parec);
        assert!(Backend::parse("other").is_err());
    }
}
