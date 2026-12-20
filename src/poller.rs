use std::io::{self, ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use crate::protocol::{self, PlcSnapshot};

// ── Constants ────────────────────────────────────────────────────────────────

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const IO_TIMEOUT: Duration = Duration::from_millis(300);
const RETRY_DRAIN_WAIT: Duration = Duration::from_millis(15);
const WARN_CONSECUTIVE_FAILURES: u32 = 3;
const RECONNECT_DELAY: Duration = Duration::from_secs(3);
const SLEEP_TICK: Duration = Duration::from_millis(100);

fn should_emit_warn(consecutive_failures: u32) -> bool {
    consecutive_failures >= WARN_CONSECUTIVE_FAILURES
}

// ── PollConfig ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct PollConfig {
    pub host: String,
    pub port: u16,
    pub station: u8,
    pub poll_ms: u64,
}

pub fn validate_inputs(
    host: &str,
    port_str: &str,
    station_str: &str,
    poll_ms_str: &str,
) -> Result<PollConfig, String> {
    // 1. empty host
    if host.trim().is_empty() {
        return Err("USR-W610 IP 주소를 입력하세요.".into());
    }

    // 2. non-integer port / station / poll_ms
    let port: i64 = port_str
        .trim()
        .parse()
        .map_err(|_| "포트, 국번, 주기는 숫자여야 합니다.".to_string())?;
    let station: i64 = station_str
        .trim()
        .parse()
        .map_err(|_| "포트, 국번, 주기는 숫자여야 합니다.".to_string())?;
    let poll_ms: i64 = poll_ms_str
        .trim()
        .parse()
        .map_err(|_| "포트, 국번, 주기는 숫자여야 합니다.".to_string())?;

    // 3. port range
    if !(1..=65535).contains(&port) {
        return Err("포트 번호는 1~65535 범위여야 합니다.".into());
    }

    // 4. station range
    if !(0..=31).contains(&station) {
        return Err("MASTER-K 국번은 0~31 범위여야 합니다.".into());
    }

    // 5. poll_ms range
    if !(30..=10000).contains(&poll_ms) {
        return Err("폴링 주기는 30~10000 ms 범위여야 합니다.".into());
    }

    Ok(PollConfig {
        host: host.trim().to_string(),
        port: port as u16,
        station: station as u8,
        poll_ms: poll_ms as u64,
    })
}

// ── PollerEvent ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub enum PollerEvent {
    Connected {
        session_id: u64,
        detail: String,
    },
    Data {
        session_id: u64,
        snapshot: PlcSnapshot,
    },
    Warn {
        session_id: u64,
        message: String,
    },
    Reconnecting {
        session_id: u64,
        message: String,
    },
}

impl PollerEvent {
    pub fn session_id(&self) -> u64 {
        match self {
            PollerEvent::Connected { session_id, .. }
            | PollerEvent::Data { session_id, .. }
            | PollerEvent::Warn { session_id, .. }
            | PollerEvent::Reconnecting { session_id, .. } => *session_id,
        }
    }
}

// ── Interruptible sleep helper ───────────────────────────────────────────────

fn interruptible_sleep(stop: &AtomicBool, duration: Duration) {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        let tick = SLEEP_TICK.min(remaining);
        thread::sleep(tick);
    }
}

// ── PollerHandle ─────────────────────────────────────────────────────────────

pub struct PollerHandle {
    _session_id: u64,
    _active_session: Arc<AtomicU64>,
    stop_flag: Arc<AtomicBool>,
}

impl PollerHandle {
    pub fn start(
        config: PollConfig,
        session_id: u64,
        active_session: Arc<AtomicU64>,
        tx: mpsc::Sender<PollerEvent>,
        on_event: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop_flag);
        let active_clone = Arc::clone(&active_session);

        thread::Builder::new()
            .name("plc-poller".into())
            .spawn(move || {
                worker_loop(
                    config,
                    session_id,
                    active_clone,
                    stop_clone,
                    tx,
                    on_event,
                );
            })
            .expect("plc-poller 스레드 생성 실패");

        PollerHandle {
            _session_id: session_id,
            _active_session: active_session,
            stop_flag,
        }
    }

    pub fn stop(&self) {
        self.stop_flag.store(true, Ordering::Relaxed);
    }
}

// ── Worker thread ────────────────────────────────────────────────────────────

fn worker_loop(
    config: PollConfig,
    session_id: u64,
    active_session: Arc<AtomicU64>,
    stop_flag: Arc<AtomicBool>,
    tx: mpsc::Sender<PollerEvent>,
    on_event: Option<Arc<dyn Fn() + Send + Sync>>,
) {
    loop {
        let is_active = || -> bool {
            !stop_flag.load(Ordering::Relaxed)
                && active_session.load(Ordering::Relaxed) == session_id
        };

        if !is_active() {
            break;
        }

        // ── Connect ──────────────────────────────────────────────────────
        let addr_str = format!("{}:{}", config.host, config.port);
        let addrs_result = addr_str.to_socket_addrs();

        let stream = match addrs_result {
            Ok(addrs) => {
                let mut last_err: Option<io::Error> = None;
                let mut connected: Option<TcpStream> = None;
                for addr in addrs {
                    if !is_active() {
                        return;
                    }
                    match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
                        Ok(s) => {
                            connected = Some(s);
                            break;
                        }
                        Err(e) => {
                            last_err = Some(e);
                        }
                    }
                }
                match connected {
                    Some(s) => Ok(s),
                    None => Err(last_err.unwrap_or_else(|| {
                        io::Error::new(ErrorKind::ConnectionRefused, "연결 실패")
                    })),
                }
            }
            Err(e) => Err(e),
        };

        let mut stream = match stream {
            Ok(s) => s,
            Err(err) => {
                let msg = format!("연결 실패 ({}) - 3초 후 재시도", err);
                let _ = tx.send(PollerEvent::Reconnecting {
                    session_id,
                    message: msg,
                });
                if let Some(ref cb) = on_event {
                    cb();
                }
                interruptible_sleep(&stop_flag, RECONNECT_DELAY);
                continue;
            }
        };

        // ── Configure stream ─────────────────────────────────────────────
        let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
        let _ = stream.set_nodelay(true);

        let detail = format!("{}:{} (국번 {})", config.host, config.port, config.station);
        let _ = tx.send(PollerEvent::Connected {
            session_id,
            detail,
        });
        if let Some(ref cb) = on_event {
            cb();
        }

        // ── Pre-build request ────────────────────────────────────────────
        let req = protocol::build_rss_request(config.station, protocol::POLL_VARIABLES);

        // ── Inner polling loop ───────────────────────────────────────────
        let mut need_drain = false;
        let mut consecutive_failures: u32 = 0;

        loop {
            if !is_active() {
                break;
            }

            let cycle_start = Instant::now();

            // Drain leftover bytes from previous cycle
            if need_drain {
                if consecutive_failures > 0 {
                    interruptible_sleep(&stop_flag, RETRY_DRAIN_WAIT);
                    if !is_active() {
                        break;
                    }
                }
                let _ = stream.set_nonblocking(true);
                let mut drain_buf = [0u8; 1024];
                loop {
                    match stream.read(&mut drain_buf) {
                        Ok(0) => break,
                        Ok(_) => continue,
                        Err(ref e)
                            if e.kind() == ErrorKind::WouldBlock
                                || e.kind() == ErrorKind::TimedOut =>
                        {
                            break;
                        }
                        Err(_) => break,
                    }
                }
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
                let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
                need_drain = false;
            }

            // Write request
            if stream.write_all(&req).is_err() {
                let msg = format!("통신 끊김 ({}) - 3초 후 자동 재연결", "write 실패");
                let _ = tx.send(PollerEvent::Reconnecting {
                    session_id,
                    message: msg,
                });
                if let Some(ref cb) = on_event {
                    cb();
                }
                break;
            }

            // Read response
            let deadline = Instant::now() + IO_TIMEOUT;
            let mut buf: Vec<u8> = Vec::new();
            let mut timed_out = false;
            let mut disconnected = false;
            let mut read_err = false;

            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    timed_out = true;
                    break;
                }
                let _ = stream.set_read_timeout(Some(remaining));

                let mut chunk = [0u8; 512];
                match stream.read(&mut chunk) {
                    Ok(0) => {
                        // Peer closed
                        disconnected = true;
                        break;
                    }
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        if protocol::has_complete_rss_frame(&buf) {
                            break;
                        }
                    }
                    Err(ref e)
                        if e.kind() == ErrorKind::WouldBlock
                            || e.kind() == ErrorKind::TimedOut =>
                    {
                        timed_out = true;
                        break;
                    }
                    Err(_) => {
                        read_err = true;
                        break;
                    }
                }
            }

            if disconnected {
                let msg =
                    "통신 끊김 (원격 호스트가 연결을 닫았습니다.) - 3초 후 자동 재연결".to_string();
                let _ = tx.send(PollerEvent::Reconnecting {
                    session_id,
                    message: msg,
                });
                if let Some(ref cb) = on_event {
                    cb();
                }
                break;
            }

            if read_err {
                let msg = format!("통신 끊김 ({}) - 3초 후 자동 재연결", "read 실패");
                let _ = tx.send(PollerEvent::Reconnecting {
                    session_id,
                    message: msg,
                });
                if let Some(ref cb) = on_event {
                    cb();
                }
                break;
            }

            let mut warn_msg: Option<String> = None;

            if timed_out {
                warn_msg = Some(if buf.is_empty() {
                    "PLC 응답 시간 초과 (배선/스위치/통신허용 확인)".into()
                } else {
                    format!(
                        "불완전 프레임 수신 ({}바이트, 통신속도/노이즈 확인)",
                        buf.len()
                    )
                });
            } else {
                // Parse response
                let expected_blocks = protocol::POLL_VARIABLES.len();
                match protocol::parse_rss_response(&buf, config.station, expected_blocks) {
                    Ok(words) => {
                        if let Some(snapshot) = protocol::decode_poll_words(&words) {
                            consecutive_failures = 0;
                            let _ = tx.send(PollerEvent::Data {
                                session_id,
                                snapshot,
                            });
                            if let Some(ref cb) = on_event {
                                cb();
                            }
                        } else {
                            warn_msg = Some("응답 워드 개수 부족".into());
                        }
                    }
                    Err(msg) => {
                        warn_msg = Some(msg);
                    }
                }
            }

            if let Some(msg) = warn_msg {
                need_drain = true;
                consecutive_failures = consecutive_failures.saturating_add(1);
                if should_emit_warn(consecutive_failures) {
                    let _ = tx.send(PollerEvent::Warn {
                        session_id,
                        message: msg,
                    });
                    if let Some(ref cb) = on_event {
                        cb();
                    }
                } else {
                    // 일시적 1~2회 유실은 경고 없이 즉시 재시도
                    continue;
                }
            }

            // Interruptible sleep for remaining poll interval
            let elapsed = cycle_start.elapsed();
            let poll_duration = Duration::from_millis(config.poll_ms);
            let sleep_time = poll_duration.saturating_sub(elapsed);
            if sleep_time > Duration::ZERO {
                interruptible_sleep(&stop_flag, sleep_time);
            }
        }

        // Immediately close the broken TCP socket before waiting RECONNECT_DELAY
        // so embedded serial-to-Wi-Fi servers (USR-W610) release the client slot at once.
        drop(stream);

        // After inner loop: wait before reconnecting
        if is_active() {
            interruptible_sleep(&stop_flag, RECONNECT_DELAY);
        }
    }
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_inputs() {
        let cfg = validate_inputs("192.168.1.100", "9000", "1", "200").unwrap();
        assert_eq!(cfg.host, "192.168.1.100");
        assert_eq!(cfg.port, 9000);
        assert_eq!(cfg.station, 1);
        assert_eq!(cfg.poll_ms, 200);
    }

    #[test]
    fn empty_host() {
        let err = validate_inputs("", "9000", "1", "200").unwrap_err();
        assert_eq!(err, "USR-W610 IP 주소를 입력하세요.");
    }

    #[test]
    fn whitespace_host() {
        let err = validate_inputs("   ", "9000", "1", "200").unwrap_err();
        assert_eq!(err, "USR-W610 IP 주소를 입력하세요.");
    }

    #[test]
    fn non_integer_port() {
        let err = validate_inputs("10.0.0.1", "abc", "1", "200").unwrap_err();
        assert_eq!(err, "포트, 국번, 주기는 숫자여야 합니다.");
    }

    #[test]
    fn non_integer_station() {
        let err = validate_inputs("10.0.0.1", "9000", "xy", "200").unwrap_err();
        assert_eq!(err, "포트, 국번, 주기는 숫자여야 합니다.");
    }

    #[test]
    fn non_integer_poll_ms() {
        let err = validate_inputs("10.0.0.1", "9000", "1", "fast").unwrap_err();
        assert_eq!(err, "포트, 국번, 주기는 숫자여야 합니다.");
    }

    #[test]
    fn port_zero() {
        let err = validate_inputs("10.0.0.1", "0", "1", "200").unwrap_err();
        assert_eq!(err, "포트 번호는 1~65535 범위여야 합니다.");
    }

    #[test]
    fn port_too_large() {
        let err = validate_inputs("10.0.0.1", "65536", "1", "200").unwrap_err();
        assert_eq!(err, "포트 번호는 1~65535 범위여야 합니다.");
    }

    #[test]
    fn station_too_large() {
        let err = validate_inputs("10.0.0.1", "9000", "32", "200").unwrap_err();
        assert_eq!(err, "MASTER-K 국번은 0~31 범위여야 합니다.");
    }

    #[test]
    fn poll_ms_too_small() {
        let err = validate_inputs("10.0.0.1", "9000", "1", "29").unwrap_err();
        assert_eq!(err, "폴링 주기는 30~10000 ms 범위여야 합니다.");
    }

    #[test]
    fn poll_ms_too_large() {
        let err = validate_inputs("10.0.0.1", "9000", "1", "10001").unwrap_err();
        assert_eq!(err, "폴링 주기는 30~10000 ms 범위여야 합니다.");
    }

    #[test]
    fn boundary_values() {
        let cfg = validate_inputs("host", "1", "0", "30").unwrap();
        assert_eq!(cfg.port, 1);
        assert_eq!(cfg.station, 0);
        assert_eq!(cfg.poll_ms, 30);

        let cfg2 = validate_inputs("host", "65535", "31", "10000").unwrap();
        assert_eq!(cfg2.port, 65535);
        assert_eq!(cfg2.station, 31);
        assert_eq!(cfg2.poll_ms, 10000);
    }

    #[test]
    fn validation_order_host_first() {
        // Even if port is also invalid, empty host should be caught first
        let err = validate_inputs("", "abc", "xy", "fast").unwrap_err();
        assert_eq!(err, "USR-W610 IP 주소를 입력하세요.");
    }

    #[test]
    fn validation_order_port_before_station() {
        // Port invalid (non-integer) caught before station check
        let err = validate_inputs("host", "abc", "32", "200").unwrap_err();
        assert_eq!(err, "포트, 국번, 주기는 숫자여야 합니다.");
    }

    #[test]
    fn validation_order_port_range_before_station_range() {
        // Port out of range caught before station range
        let err = validate_inputs("host", "0", "32", "200").unwrap_err();
        assert_eq!(err, "포트 번호는 1~65535 범위여야 합니다.");
    }

    #[test]
    fn validation_order_station_range_before_poll_range() {
        // Station out of range caught before poll_ms range
        let err = validate_inputs("host", "9000", "32", "10001").unwrap_err();
        assert_eq!(err, "MASTER-K 국번은 0~31 범위여야 합니다.");
    }

    #[test]
    fn trim_whitespace() {
        let cfg = validate_inputs(" 10.0.0.1 ", " 9000 ", " 1 ", " 200 ").unwrap();
        assert_eq!(cfg.host, "10.0.0.1");
        assert_eq!(cfg.port, 9000);
        assert_eq!(cfg.station, 1);
        assert_eq!(cfg.poll_ms, 200);
    }

    #[test]
    fn warn_threshold_behavior() {
        assert!(!should_emit_warn(0));
        assert!(!should_emit_warn(1));
        assert!(!should_emit_warn(2));
        assert!(should_emit_warn(3));
        assert!(should_emit_warn(4));
    }

    #[test]
    fn transient_timeout_retries_silently_without_warn() {
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
            let mut req_buf = [0u8; 256];
            // 1st request: intentionally drop (no response)
            let _ = sock.read(&mut req_buf);
            // 2nd request (immediate retry): reply with valid ACK
            if let Ok(n) = sock.read(&mut req_buf) {
                if n > 0 {
                    let ack = protocol::build_rss_ack(1, &[0x0001, 0x0000, 0x0001, 0x0002], true, 'r');
                    let _ = sock.write_all(&ack);
                    let _ = sock.flush();
                }
            }
            thread::sleep(Duration::from_millis(200));
        });

        let active = Arc::new(AtomicU64::new(1));
        let (tx, rx) = mpsc::channel();
        let cfg = PollConfig {
            host: "127.0.0.1".into(),
            port,
            station: 1,
            poll_ms: 100,
        };
        let handle = PollerHandle::start(cfg, 1, Arc::clone(&active), tx, None);

        let mut saw_warn = false;
        let mut saw_data = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && !saw_data {
            if let Ok(ev) = rx.recv_timeout(Duration::from_millis(100)) {
                match ev {
                    PollerEvent::Warn { .. } => saw_warn = true,
                    PollerEvent::Data { snapshot, .. } => {
                        assert_eq!(snapshot.p4, 0x0001);
                        assert_eq!(snapshot.d1, 0x0002);
                        saw_data = true;
                    }
                    _ => {}
                }
            }
        }

        handle.stop();
        let _ = server.join();
        assert!(!saw_warn, "1회 일시 타임아웃에서는 경고가 발생하지 않아야 합니다");
        assert!(saw_data, "즉시 재시도로 정상 Data를 수신해야 합니다");
    }

    #[test]
    fn consecutive_timeouts_emit_warn_after_threshold() {
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = thread::spawn(move || {
            let (_sock, _) = listener.accept().unwrap();
            // Keep socket open but never reply
            thread::sleep(Duration::from_millis(1500));
        });

        let active = Arc::new(AtomicU64::new(1));
        let (tx, rx) = mpsc::channel();
        let cfg = PollConfig {
            host: "127.0.0.1".into(),
            port,
            station: 1,
            poll_ms: 100,
        };
        let handle = PollerHandle::start(cfg, 1, Arc::clone(&active), tx, None);

        let mut saw_warn = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && !saw_warn {
            if let Ok(PollerEvent::Warn { message, .. }) =
                rx.recv_timeout(Duration::from_millis(100))
            {
                assert!(message.contains("PLC 응답 시간 초과"));
                saw_warn = true;
            }
        }

        handle.stop();
        let _ = server.join();
        assert!(saw_warn, "3회 연속 타임아웃 시 경고가 발생해야 합니다");
    }

    #[test]
    fn poller_loopback_data_and_partial_frame_warning() {
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut req_buf = [0u8; 256];

            // 1st poll: reply with valid 4-word ACK
            let n = sock.read(&mut req_buf).unwrap();
            assert!(n > 0);
            let ack = protocol::build_rss_ack(0, &[0x0003, 0x0000, 0x0001, 0x0002], true, 'r');
            sock.write_all(&ack).unwrap();

            // Next 3 consecutive polls: reply with incomplete garbage bytes to trigger partial-frame Warn
            for _ in 0..WARN_CONSECUTIVE_FAILURES {
                if let Ok(n2) = sock.read(&mut req_buf) {
                    if n2 > 0 {
                        let _ = sock.write_all(b"GARBAGE");
                    }
                }
            }
            thread::sleep(Duration::from_millis(500));
        });

        let active = Arc::new(AtomicU64::new(1));
        let (tx, rx) = mpsc::channel();
        let handle = PollerHandle::start(
            PollConfig {
                host: "127.0.0.1".into(),
                port,
                station: 0,
                poll_ms: 50,
            },
            1,
            Arc::clone(&active),
            tx,
            None,
        );

        let ev1 = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(matches!(ev1, PollerEvent::Connected { .. }));

        let ev2 = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        match ev2 {
            PollerEvent::Data { snapshot, .. } => {
                assert_eq!(snapshot.p0, 0x0003);
                assert_eq!(snapshot.p4, 0x0001);
                assert_eq!(snapshot.d1, 0x0002);
            }
            other => panic!("expected Data event, got {:?}", other),
        }

        let ev3 = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        match ev3 {
            PollerEvent::Warn { message, .. } => {
                assert!(
                    message.contains("불완전 프레임 수신"),
                    "expected partial frame warning, got: {}",
                    message
                );
            }
            other => panic!("expected Warn event, got {:?}", other),
        }

        handle.stop();
        server.join().unwrap();
    }
}
