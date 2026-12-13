use std::env;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::os::unix::io::AsRawFd;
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

    pub const F_SETPIPE_SZ: c_int = 1031;
    pub const MCL_CURRENT: c_int = 1;
    pub const MCL_FUTURE: c_int = 2;

    pub const SOL_SOCKET: c_int = 1;
    pub const SO_SNDBUF: c_int = 7;
    pub const SO_PRIORITY: c_int = 12;

    pub const IPPROTO_IP: c_int = 0;
    pub const IP_TOS: c_int = 1;
    pub const IPTOS_LOWDELAY: c_int = 0x10;

    pub const IPPROTO_IPV6: c_int = 41;
    pub const IPV6_TCLASS: c_int = 67;

    pub const IPPROTO_TCP: c_int = 6;
    pub const TCP_NODELAY: c_int = 1;
    pub const TCP_QUICKACK: c_int = 12;

    pub const SCHED_FIFO: c_int = 1;
    pub const SCHED_RR: c_int = 2;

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
        unsafe { mlockall(MCL_CURRENT | MCL_FUTURE) == 0 }
    }

    pub fn is_realtime_scheduler() -> bool {
        let pol = unsafe { sched_getscheduler(0) };
        pol == SCHED_FIFO || pol == SCHED_RR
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
}

struct Config {
    host: String,
    port: u16,
    source: String,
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
            source: "@DEFAULT_MONITOR@".to_string(),
            rate: 48_000,
            channels: 2,
            chunk_ms: 5,
            capture_latency_ms: 5,
            process_time_ms: 5,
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
         \x20 --source <name>              Pulse/PipeWire source (default: @DEFAULT_MONITOR@)\n\
         \x20 --rate <hz>                  Sample rate (default: 48000)\n\
         \x20 --channels <1|2>             Channel count (default: 2)\n\
         \x20 --chunk-ms <ms>              Packet size in ms (default: 5)\n\
         \x20 --capture-latency-ms <ms>    parec --latency-msec (default: 5)\n\
         \x20 --process-time-ms <ms>       parec --process-time-msec (default: 5)\n\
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
            "--source" => cfg.source = next_val(&mut i, flag)?,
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

fn configure_tcp_socket(stream: &TcpStream, is_v6: bool) {
    let _ = stream.set_nodelay(true);
    let fd = stream.as_raw_fd();
    #[cfg(target_os = "linux")]
    {
        sys::set_sock_int(fd, sys::IPPROTO_TCP, sys::TCP_NODELAY, 1);
        sys::set_sock_int(fd, sys::IPPROTO_TCP, sys::TCP_QUICKACK, 1);
        sys::set_sock_int(fd, sys::SOL_SOCKET, sys::SO_SNDBUF, 8_192);
        sys::set_sock_int(fd, sys::SOL_SOCKET, sys::SO_PRIORITY, 6);
        if is_v6 {
            sys::set_sock_int(fd, sys::IPPROTO_IPV6, sys::IPV6_TCLASS, sys::IPTOS_LOWDELAY);
        } else {
            sys::set_sock_int(fd, sys::IPPROTO_IP, sys::IP_TOS, sys::IPTOS_LOWDELAY);
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (fd, is_v6);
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

fn send_format_packet(stream: &mut TcpStream, rate: u32, channels: u16) -> io::Result<()> {
    let json = format!("{{\"rate\":{rate},\"ch\":{channels}}}");
    let json_bytes = json.as_bytes();
    let msg_len = (1 + json_bytes.len()) as u32;
    let mut pkt = Vec::with_capacity(4 + msg_len as usize);
    pkt.extend_from_slice(&msg_len.to_be_bytes());
    pkt.push(1);
    pkt.extend_from_slice(json_bytes);
    write_all_interruptible(stream, &pkt)
}

fn spawn_parec(cfg: &Config, chunk_bytes: usize) -> io::Result<(ChildGuard, std::process::ChildStdout)> {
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

    if let Some(frames) = cfg.node_latency_frames {
        let ratio = format!("{frames}/{}", cfg.rate);
        cmd.arg(format!("--property=node.latency={ratio}"));
        cmd.env("PIPEWIRE_LATENCY", ratio);
    }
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

fn run_session(cfg: &Config, addr: SocketAddr) -> io::Result<()> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3))?;
    configure_tcp_socket(&stream, addr.is_ipv6());
    send_format_packet(&mut stream, cfg.rate, cfg.channels)?;

    let frames_per_chunk = (cfg.rate as usize * cfg.chunk_ms as usize) / 1000;
    let frame_bytes = cfg.channels as usize * 2;
    let chunk_bytes = frames_per_chunk.max(1) * frame_bytes;

    let (_guard, mut stdout) = spawn_parec(cfg, chunk_bytes)?;

    if !cfg.quiet {
        eprintln!(
            "[connected] {} | {} Hz {} ch | chunk={} ms ({} B) | capture_lat={} ms",
            addr, cfg.rate, cfg.channels, cfg.chunk_ms, chunk_bytes, cfg.capture_latency_ms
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
        write_all_interruptible(&mut stream, &frame_buf)?;

        packets += 1;
        bytes_sent += chunk_bytes as u64;

        #[cfg(target_os = "linux")]
        if (packets & 31) == 0 {
            sys::set_sock_int(stream.as_raw_fd(), sys::IPPROTO_TCP, sys::TCP_QUICKACK, 1);
        }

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
