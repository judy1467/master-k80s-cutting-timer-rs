use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use clap::Parser;
use serialport::SerialPort;

use cutting_timer::protocol;

// ── CLI ───────────────────────────────────────────────────────────────────────

#[derive(Parser)]
#[command(name = "mock_plc")]
struct Args {
    /// 시리얼 포트
    #[arg(long, default_value = "COM3")]
    port: String,

    /// 통신 속도
    #[arg(long, default_value = "9600")]
    baud: u32,

    /// PLC 국번 0~31
    #[arg(long, default_value = "0", value_parser = clap::value_parser!(u8).range(0..=31))]
    station: u8,

    /// Optional TCP server port (e.g. --tcp 8899)
    #[arg(long)]
    tcp: Option<u16>,
}

// ── MockState ─────────────────────────────────────────────────────────────────

struct MockState {
    p0_word: u16,
    p1_word: u16,
    p4_word: u16,
    d1_val: u16,
    auto_mode: bool,
    station: u8,
}

impl MockState {
    fn new(station: u8) -> Self {
        Self {
            p0_word: 0x0001,
            p1_word: 0x0000,
            p4_word: 0x0000,
            d1_val: 1,
            auto_mode: true,
            station,
        }
    }

    fn read_word(&self, var_name: &str) -> Option<u16> {
        let key = var_name.to_ascii_uppercase();
        match key.as_str() {
            "%PW0" | "%PW00" | "%PW000" | "%PW0000" => Some(self.p0_word),
            "%PW1" | "%PW01" | "%PW001" | "%PW0001" => Some(self.p1_word),
            "%PW4" | "%PW04" | "%PW004" | "%PW0004" => Some(self.p4_word),
            "%DW1" | "%DW01" | "%DW001" | "%DW0001" => Some(self.d1_val),
            _ => None,
        }
    }
}

// ── Protocol helpers ──────────────────────────────────────────────────────────

fn handle_request_frame(frame: &[u8], state: &MockState) -> Option<Vec<u8>> {
    let eot_idx = frame.iter().position(|&b| b == protocol::EOT)?;
    if frame[0] != protocol::ENQ {
        return None;
    }

    let payload = std::str::from_utf8(&frame[1..eot_idx])
        .ok()
        .filter(|s| s.is_ascii())?;

    if payload.len() < 7 {
        return None;
    }

    let req_station = u8::from_str_radix(&payload[0..2], 16).ok()?;

    if req_station != state.station {
        return None;
    }

    let cmd_char = payload.as_bytes()[2];
    let cmd_type = &payload[3..5];
    let use_bcc = cmd_char.is_ascii_lowercase();

    if use_bcc {
        if frame.len() < eot_idx + 3 {
            return Some(protocol::build_rss_nak(state.station, "6050", true, cmd_char as char));
        }
        let recv_bcc = {
            let s = std::str::from_utf8(&frame[eot_idx + 1..eot_idx + 3])
                .ok()
                .filter(|s| s.is_ascii())?;
            s.to_ascii_uppercase()
        };
        let calc_bcc: u8 = frame[..=eot_idx].iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
        let calc_bcc_str = format!("{:02X}", calc_bcc);
        if recv_bcc != calc_bcc_str {
            return Some(protocol::build_rss_nak(state.station, "6050", true, cmd_char as char));
        }
    }

    if cmd_char.to_ascii_lowercase() != b'r' || cmd_type != "SS" {
        return Some(protocol::build_rss_nak(state.station, "0031", use_bcc, cmd_char as char));
    }

    let block_cnt = match u8::from_str_radix(&payload[5..7], 16) {
        Ok(v) => v,
        Err(_) => return Some(protocol::build_rss_nak(state.station, "0011", use_bcc, cmd_char as char)),
    };

    if block_cnt < 1 || block_cnt > 16 {
        return Some(protocol::build_rss_nak(state.station, "1232", use_bcc, cmd_char as char));
    }

    let mut pos: usize = 7;
    let mut var_names: Vec<&str> = Vec::new();

    for _ in 0..block_cnt {
        if pos + 2 > payload.len() {
            return Some(protocol::build_rss_nak(state.station, "7132", use_bcc, cmd_char as char));
        }
        let vlen = match u8::from_str_radix(&payload[pos..pos + 2], 16) {
            Ok(v) => v as usize,
            Err(_) => return Some(protocol::build_rss_nak(state.station, "0011", use_bcc, cmd_char as char)),
        };
        pos += 2;
        if vlen == 0 || pos + vlen > payload.len() {
            return Some(protocol::build_rss_nak(state.station, "7132", use_bcc, cmd_char as char));
        }
        var_names.push(&payload[pos..pos + vlen]);
        pos += vlen;
    }

    let mut values: Vec<u16> = Vec::new();
    for &vname in &var_names {
        match state.read_word(vname) {
            Some(val) => values.push(val),
            None => return Some(protocol::build_rss_nak(state.station, "1132", use_bcc, cmd_char as char)),
        }
    }

    Some(protocol::build_rss_ack(state.station, &values, use_bcc, cmd_char as char))
}

// ── Frame extraction from buffer ──────────────────────────────────────────────

/// Extract complete frames from `buf`, returning (frames, remaining_buf).
fn extract_frames(buf: &[u8]) -> (Vec<Vec<u8>>, Vec<u8>) {
    let mut frames = Vec::new();
    let mut remaining = buf.to_vec();

    loop {
        let eot_idx = match remaining.iter().position(|&b| b == protocol::EOT) {
            Some(i) => i,
            None => break,
        };
        let enq_idx = match remaining[..eot_idx].iter().rposition(|&b| b == protocol::ENQ) {
            Some(i) => i,
            None => {
                remaining = remaining[eot_idx + 1..].to_vec();
                continue;
            }
        };

        // Check if lowercase command char at enq_idx+3 (rSS vs RSS)
        let is_lower_cmd = enq_idx + 3 < eot_idx
            && remaining[enq_idx + 3].is_ascii_lowercase()
            && remaining[enq_idx + 3].is_ascii_alphabetic();
        let frame_end = if is_lower_cmd { eot_idx + 3 } else { eot_idx + 1 };

        if remaining.len() < frame_end {
            break;
        }

        frames.push(remaining[enq_idx..frame_end].to_vec());
        remaining = remaining[frame_end..].to_vec();
    }

    (frames, remaining)
}

// ── Auto cycle thread ─────────────────────────────────────────────────────────

fn auto_cycle_thread(state: Arc<Mutex<MockState>>, running: Arc<AtomicBool>) {
    loop {
        if !running.load(Ordering::Relaxed) {
            break;
        }

        let is_auto = state.lock().unwrap().auto_mode;

        if is_auto {
            // Step 1: 대기 / 소재 이송
            {
                let mut s = state.lock().unwrap();
                s.p0_word = 0b0000_0000_0000_0011;
                s.p4_word = 0b0000_0000_0001_0000;
                s.d1_val = 1;
            }
            if interruptible_sleep(2.0, &running, &state) {
                continue;
            }
            if !state.lock().unwrap().auto_mode {
                continue;
            }

            // Step 2: 절단 시작
            {
                let mut s = state.lock().unwrap();
                s.p0_word = 0b0000_0100_0000_0001;
                s.p4_word = 0b0000_0000_0000_0001;
                s.d1_val = 2;
            }
            println!("[모의 PLC] ▶ 절단 시작 (P040 ON, D0001=2)");
            if interruptible_sleep(3.2, &running, &state) {
                continue;
            }
            if !state.lock().unwrap().auto_mode {
                continue;
            }

            // Step 3: 절단 종료
            {
                let mut s = state.lock().unwrap();
                s.p0_word = 0b0001_0000_0000_0001;
                s.p4_word = 0b0000_0000_0100_0000;
                s.d1_val = 4;
            }
            println!("[모의 PLC] ■ 절단 종료 (P040 OFF, D0001=4)");
            if interruptible_sleep(2.0, &running, &state) {
                continue;
            }
        } else {
            thread::sleep(Duration::from_millis(200));
        }
    }
}

/// Sleep for `secs` in 100ms chunks. Returns true if interrupted (running=false or auto_mode=false).
fn interruptible_sleep(secs: f64, running: &Arc<AtomicBool>, state: &Arc<Mutex<MockState>>) -> bool {
    let total_ms = (secs * 1000.0) as u64;
    let mut elapsed = 0u64;
    while elapsed < total_ms {
        if !running.load(Ordering::Relaxed) {
            return true;
        }
        if !state.lock().unwrap().auto_mode {
            return true;
        }
        let chunk = 100u64.min(total_ms - elapsed);
        thread::sleep(Duration::from_millis(chunk));
        elapsed += chunk;
    }
    false
}

// ── Serial responder ──────────────────────────────────────────────────────────

fn serial_responder(
    port: &mut Box<dyn SerialPort>,
    state: Arc<Mutex<MockState>>,
    running: Arc<AtomicBool>,
) {
    let mut buf: Vec<u8> = Vec::new();
    let mut read_buf = [0u8; 256];

    while running.load(Ordering::Relaxed) {
        match port.read(&mut read_buf) {
            Ok(0) => continue,
            Ok(n) => {
                buf.extend_from_slice(&read_buf[..n]);
                if buf.len() > 4096 {
                    let start = buf.len() - 1024;
                    buf = buf[start..].to_vec();
                }

                let (frames, new_buf) = extract_frames(&buf);
                buf = new_buf;

                for frame in frames {
                    let resp = {
                        let s = state.lock().unwrap();
                        handle_request_frame(&frame, &s)
                    };
                    if let Some(resp_bytes) = resp {
                        if port.write_all(&resp_bytes).is_err() {
                            println!("[모의 PLC] 시리얼 쓰기 오류");
                            break;
                        }
                    }
                }
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::TimedOut => continue,
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                println!("[모의 PLC] 시리얼 오류: {}", e);
                break;
            }
        }
    }
}

// ── TCP responder ─────────────────────────────────────────────────────────────

fn tcp_responder(
    listener: TcpListener,
    state: Arc<Mutex<MockState>>,
    running: Arc<AtomicBool>,
) {
    while running.load(Ordering::Relaxed) {
        // Accept with timeout by setting read timeout on listener
        listener
            .set_nonblocking(true)
            .expect("set_nonblocking failed");

        let (mut stream, addr) = loop {
            match listener.accept() {
                Ok((s, a)) => break (s, a),
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if !running.load(Ordering::Relaxed) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(50));
                }
                Err(e) => {
                    println!("[모의 PLC] TCP accept 오류: {}", e);
                    thread::sleep(Duration::from_millis(50));
                }
            }
        };

        println!("[모의 PLC] TCP 클라이언트 연결: {}", addr);
        stream.set_nonblocking(false).expect("set_nonblocking failed");
        let _ = stream.set_nodelay(true);

        let mut buf: Vec<u8> = Vec::new();
        let mut read_buf = [0u8; 256];

        'client: loop {
            if !running.load(Ordering::Relaxed) {
                break;
            }

            // Set read timeout so we can check running periodically
            stream
                .set_read_timeout(Some(Duration::from_millis(100)))
                .expect("set_read_timeout failed");

            match stream.read(&mut read_buf) {
                Ok(0) => {
                    // Client disconnected
                    println!("[모의 PLC] TCP 클라이언트 종료: {}", addr);
                    break 'client;
                }
                Ok(n) => {
                    buf.extend_from_slice(&read_buf[..n]);
                    if buf.len() > 4096 {
                        let start = buf.len() - 1024;
                        buf = buf[start..].to_vec();
                    }

                    let (frames, new_buf) = extract_frames(&buf);
                    buf = new_buf;

                    for frame in frames {
                        let resp = {
                            let s = state.lock().unwrap();
                            handle_request_frame(&frame, &s)
                        };
                        if let Some(resp_bytes) = resp {
                            if stream.write_all(&resp_bytes).is_err() {
                                println!("[모의 PLC] TCP 쓰기 오류");
                                break 'client;
                            }
                        }
                    }
                }
                Err(ref e)
                    if e.kind() == std::io::ErrorKind::TimedOut
                        || e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::Interrupted =>
                {
                    continue
                }
                Err(e) => {
                    println!("[모의 PLC] TCP 읽기 오류: {}", e);
                    break 'client;
                }
            }
        }
    }
}

// ── Main ──────────────────────────────────────────────────────────────────────

fn main() {
    let args = Args::parse();

    println!(
        "=== MASTER-K80S 모의 PLC 시뮬레이터 ({}, {}bps, 국번 {}) ===",
        if let Some(tcp_port) = args.tcp {
            format!("TCP:{}", tcp_port)
        } else {
            args.port.clone()
        },
        args.baud,
        args.station
    );

    let state = Arc::new(Mutex::new(MockState::new(args.station)));
    let running = Arc::new(AtomicBool::new(true));

    // Auto cycle thread
    let t_auto = thread::spawn({
        let state = Arc::clone(&state);
        let running = Arc::clone(&running);
        move || auto_cycle_thread(state, running)
    });

    // Transport: serial or TCP
    let t_transport = if let Some(tcp_port) = args.tcp {
        let listener = TcpListener::bind(("127.0.0.1", tcp_port))
            .unwrap_or_else(|e| {
                println!("TCP 바인드 실패 (127.0.0.1:{}): {}", tcp_port, e);
                std::process::exit(1);
            });
        println!("[모의 PLC] TCP 서버 대기: 127.0.0.1:{}", tcp_port);
        thread::spawn({
            let state = Arc::clone(&state);
            let running = Arc::clone(&running);
            move || tcp_responder(listener, state, running)
        })
    } else {
        let mut port = serialport::new(&args.port, args.baud)
            .timeout(Duration::from_millis(100))
            .open()
            .unwrap_or_else(|e| {
                println!("포트 열기 실패 ({}): {}", args.port, e);
                std::process::exit(1);
            });
        thread::spawn({
            let state = Arc::clone(&state);
            let running = Arc::clone(&running);
            move || serial_responder(&mut port, state, running)
        })
    };

    // Interactive stdin loop
    println!(
        "명령어: [a] 자동 반복(기본) | [1] 수동 절단시작(P040 ON) | [0] 수동 절단종료(P040 OFF) | [q] 종료"
    );

    let mut line = String::new();
    loop {
        line.clear();
        match std::io::stdin().read_line(&mut line) {
            Ok(0) => {
                // EOF
                running.store(false, Ordering::Relaxed);
                break;
            }
            Ok(_) => {}
            Err(_) => {
                running.store(false, Ordering::Relaxed);
                break;
            }
        }

        let cmd = line.trim().to_ascii_lowercase();
        match cmd.as_str() {
            "q" => {
                running.store(false, Ordering::Relaxed);
                break;
            }
            "a" => {
                state.lock().unwrap().auto_mode = true;
                println!("[모의 PLC] 자동 사이클 모드 ON");
            }
            "1" => {
                let mut s = state.lock().unwrap();
                s.auto_mode = false;
                s.p4_word = 0x0001;
                s.d1_val = 2;
                println!("[모의 PLC] 수동: P040 ON (D0001=2)");
            }
            "0" => {
                let mut s = state.lock().unwrap();
                s.auto_mode = false;
                s.p4_word = 0x0000;
                s.d1_val = 4;
                println!("[모의 PLC] 수동: P040 OFF (D0001=4)");
            }
            _ => {}
        }
    }

    let _ = t_auto.join();
    let _ = t_transport.join();
    println!("모의 PLC 종료");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_poller_request_and_mock_ack() {
        let mut state = MockState::new(0);
        state.p0_word = 0x0401;
        state.p1_word = 0x0000;
        state.p4_word = 0x0001;
        state.d1_val = 2;

        let req = protocol::build_rss_request(0, protocol::POLL_VARIABLES);
        let (frames, rem) = extract_frames(&req);
        assert!(rem.is_empty());
        assert_eq!(frames.len(), 1);

        let resp = handle_request_frame(&frames[0], &state).expect("expected ACK response");
        assert_eq!(resp[0], protocol::ACK);
        assert!(protocol::has_complete_rss_frame(&resp));

        let words = protocol::parse_rss_response(&resp, 0, protocol::POLL_VARIABLES.len())
            .expect("ACK should parse cleanly");
        assert_eq!(words, vec![0x0401, 0x0000, 0x0001, 2]);
    }
}
