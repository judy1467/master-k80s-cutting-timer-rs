// protocol.rs — MASTER-K Cnet rSS protocol module

// ── Control characters ───────────────────────────────────────────────
pub const ENQ: u8 = 0x05;
pub const EOT: u8 = 0x04;
pub const ACK: u8 = 0x06;
pub const ETX: u8 = 0x03;
pub const NAK: u8 = 0x15;

// ── Defaults ─────────────────────────────────────────────────────────
pub const DEFAULT_HOST: &str = "192.168.0.24";
pub const DEFAULT_PORT: u16 = 8899;
pub const DEFAULT_STATION: u8 = 0;
pub const DEFAULT_POLL_MS: u64 = 100;

pub const POLL_VARIABLES: &[&str] = &["%PW000", "%PW001", "%PW004", "%DW001"];

// ── Bit name tables ──────────────────────────────────────────────────
pub const INPUT_BITS_0: [&str; 16] = [
    "P000", "P001", "P002", "P003", "P004", "P005", "P006", "P007",
    "P008", "P009", "P00A", "P00B", "P00C", "P00D", "P00E", "P00F",
];

pub const INPUT_BITS_1: [&str; 16] = [
    "P010", "P011", "P012", "P013", "P014", "P015", "P016", "P017",
    "P018", "P019", "P01A", "P01B", "P01C", "P01D", "P01E", "P01F",
];

pub const OUTPUT_BITS: [&str; 16] = [
    "P040", "P041", "P042", "P043", "P044", "P045", "P046", "P047",
    "P048", "P049", "P04A", "P04B", "P04C", "P04D", "P04E", "P04F",
];

pub const ALL_BITS: [&str; 48] = [
    // INPUT_BITS_0
    "P000", "P001", "P002", "P003", "P004", "P005", "P006", "P007",
    "P008", "P009", "P00A", "P00B", "P00C", "P00D", "P00E", "P00F",
    // INPUT_BITS_1
    "P010", "P011", "P012", "P013", "P014", "P015", "P016", "P017",
    "P018", "P019", "P01A", "P01B", "P01C", "P01D", "P01E", "P01F",
    // OUTPUT_BITS
    "P040", "P041", "P042", "P043", "P044", "P045", "P046", "P047",
    "P048", "P049", "P04A", "P04B", "P04C", "P04D", "P04E", "P04F",
];

// ── PlcSnapshot ──────────────────────────────────────────────────────

/// Decoded PLC word values from a single rSS poll response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlcSnapshot {
    pub p0: u16,
    pub p1: u16,
    pub p4: u16,
    pub d1: u16,
}

impl PlcSnapshot {
    /// Return the state of a single bit identified by `name` (e.g. "P003").
    ///
    /// The name is looked up in [`ALL_BITS`]; the corresponding word is
    /// selected and the bit position within that word is extracted
    /// (LSB = bit 0).
    pub fn bit(&self, name: &str) -> bool {
        if !name.is_ascii() || name.len() != 4 {
            return false;
        }
        let upper = name.to_ascii_uppercase();
        let prefix = &upper[..3]; // "P00", "P01", "P04"
        let bit_offset: u32 = match u8::from_str_radix(&upper[3..], 16) {
            Ok(v) => v as u32,
            Err(_) => return false,
        };
        let word = match prefix {
            "P00" => self.p0,
            "P01" => self.p1,
            "P04" => self.p4,
            _ => return false,
        };
        (word >> bit_offset) & 1 == 1
    }

    /// Return a 48-element array of bit states in [`ALL_BITS`] order.
    pub fn to_bit_map(&self) -> [bool; 48] {
        let mut map = [false; 48];
        for (i, name) in ALL_BITS.iter().enumerate() {
            map[i] = self.bit(name);
        }
        map
    }
}

// ── BCC ──────────────────────────────────────────────────────────────

/// Compute the 2-byte uppercase ASCII hex BCC (sum of all bytes & 0xFF).
pub fn calc_bcc(data: &[u8]) -> [u8; 2] {
    let sum = data.iter().fold(0u32, |acc, &b| acc + b as u32) & 0xFF;
    let hi = (sum >> 4) as u8;
    let lo = (sum & 0x0F) as u8;
    [
        if hi < 10 { b'0' + hi } else { b'A' + hi - 10 },
        if lo < 10 { b'0' + lo } else { b'A' + lo - 10 },
    ]
}

// ── Request builder ──────────────────────────────────────────────────

/// Build a MASTER-K rSS (direct variable read) request frame.
///
/// Frame layout: `ENQ` + `station:02X` + `"rSS"` + `block_cnt:02X`
/// + (`var_len:02X` + `var_ascii`)… + `EOT` + `BCC`
pub fn build_rss_request(station: u8, variables: &[&str]) -> Vec<u8> {
    let block_cnt = variables.len();
    let mut body = String::with_capacity(64);
    // station as 2-digit uppercase hex
    body.push_str(&format!("{:02X}", station));
    body.push_str("rSS");
    body.push_str(&format!("{:02X}", block_cnt));
    for var in variables {
        body.push_str(&format!("{:02X}", var.len()));
        body.push_str(var);
    }

    let mut frame = Vec::with_capacity(1 + body.len() + 1 + 2);
    frame.push(ENQ);
    frame.extend_from_slice(body.as_bytes());
    frame.push(EOT);

    let bcc = calc_bcc(&frame);
    frame.push(bcc[0]);
    frame.push(bcc[1]);
    frame
}

/// Look up the index (0..48) of a bit name (case-insensitive) in [`ALL_BITS`].
pub fn bit_index(name: &str) -> Option<usize> {
    ALL_BITS
        .iter()
        .position(|candidate| candidate.eq_ignore_ascii_case(name.trim()))
}

// ── Frame completeness check ─────────────────────────────────────────

/// Return `true` when the buffer contains at least one complete,
/// structurally plausible rSS response frame (header ACK/NAK, >=5 printable
/// ASCII payload bytes, ETX, and 2 BCC bytes).
///
/// Pairing each `ETX` with its nearest preceding `ACK`/`NAK` ignores stale
/// partial frames or control-byte serial noise ahead of a real response.
pub fn has_complete_rss_frame(buf: &[u8]) -> bool {
    let mut search_start = 0;
    while let Some(rel_etx) = buf[search_start..].iter().position(|&c| c == ETX) {
        let etx_abs = search_start + rel_etx;
        if let Some(rel_hdr) = buf[search_start..etx_abs]
            .iter()
            .rposition(|&b| b == ACK || b == NAK)
        {
            let hdr_abs = search_start + rel_hdr;
            let payload = &buf[hdr_abs + 1..etx_abs];
            if payload.len() >= 5
                && payload.iter().all(|b| b.is_ascii_graphic())
                && buf.len() >= etx_abs + 3
            {
                return true;
            }
        }
        search_start = etx_abs + 1;
    }
    false
}

/// Return `true` when the buffer contains at least one complete,
/// structurally plausible rSS response frame matching `expected_station`.
///
/// Prevents delayed frames from a previous station on a shared RS-485 bus
/// from prematurely terminating the current station's read loop.
pub fn has_complete_rss_frame_for_station(buf: &[u8], expected_station: u8) -> bool {
    let mut search_start = 0;
    while let Some(rel_etx) = buf[search_start..].iter().position(|&c| c == ETX) {
        let etx_abs = search_start + rel_etx;
        let header_slice = &buf[search_start..etx_abs];
        for rel_hdr in (0..header_slice.len()).rev() {
            let b = header_slice[rel_hdr];
            if b != ACK && b != NAK {
                continue;
            }
            let hdr_abs = search_start + rel_hdr;
            let payload = &buf[hdr_abs + 1..etx_abs];
            if payload.len() >= 5
                && payload.iter().all(|b| b.is_ascii_graphic())
                && buf.len() >= etx_abs + 3
            {
                let station_match = std::str::from_utf8(&payload[0..2])
                    .ok()
                    .and_then(|s| u8::from_str_radix(s, 16).ok())
                    == Some(expected_station);
                if station_match {
                    return true;
                }
            }
        }
        search_start = etx_abs + 1;
    }
    false
}

// ── Response parser ──────────────────────────────────────────────────

/// Parse a single candidate `(hdr_idx, etx_idx)` rSS response slice.
fn parse_single_rss_frame(
    raw: &[u8],
    hdr_idx: usize,
    etx_idx: usize,
    expected_station: u8,
    expected_blocks: usize,
) -> Result<Vec<u16>, String> {
    // ── Step 2: BCC bytes must be present ───────────────────────────
    if raw.len() < etx_idx + 3 {
        return Err("BCC 바이트 누락".to_string());
    }

    // ── Step 3: verify BCC ──────────────────────────────────────────
    let frame_wo_bcc = &raw[hdr_idx..=etx_idx];
    let recv_bcc_hi = raw[etx_idx + 1];
    let recv_bcc_lo = raw[etx_idx + 2];
    let recv_bcc_str = format!("{}{}", recv_bcc_hi as char, recv_bcc_lo as char);
    let expected_bcc = calc_bcc(frame_wo_bcc);
    let expected_bcc_str = format!("{}{}", expected_bcc[0] as char, expected_bcc[1] as char);
    if recv_bcc_hi != expected_bcc[0] || recv_bcc_lo != expected_bcc[1] {
        return Err(format!(
            "BCC 체크섬 불일치 (수신: {}, 기대: {})",
            recv_bcc_str, expected_bcc_str,
        ));
    }

    // ── Step 4: decode payload (between header and ETX) ─────────────
    let header = raw[hdr_idx];
    let payload_bytes = &raw[hdr_idx + 1..etx_idx];
    if !payload_bytes.iter().all(|b| b.is_ascii_graphic()) {
        return Err("ASCII 디코딩 실패".to_string());
    }
    let payload = match std::str::from_utf8(payload_bytes) {
        Ok(s) => s,
        Err(_) => return Err("ASCII 디코딩 실패".to_string()),
    };

    // ── Step 5: minimum payload length ──────────────────────────────
    if payload.len() < 5 {
        return Err(format!("응답 헤더 길이 부족: {}", payload));
    }

    // ── Step 6: parse station from payload[0..2] ────────────────────
    let resp_station = match u8::from_str_radix(&payload[0..2], 16) {
        Ok(v) => v,
        Err(_) => {
            return Err(format!(
                "국번 파싱 실패: {}",
                &payload[..2.min(payload.len())]
            ))
        }
    };

    // ── Step 7: station match ───────────────────────────────────────
    if resp_station != expected_station {
        return Err(format!(
            "국번 불일치 (기대: {}, 수신: {})",
            expected_station, resp_station,
        ));
    }

    // ── Step 8: command echo "rSS" ──────────────────────────────────
    if &payload[2..5] != "rSS" {
        return Err(format!("명령어 에코 불일치: {}", &payload[2..5]));
    }

    // ── Step 9: NAK handling ────────────────────────────────────────
    if header == NAK {
        let err_code = if payload.len() > 5 {
            &payload[5..]
        } else {
            "UNKNOWN"
        };
        return Err(format!("PLC NAK 응답 (에러코드: {})", err_code));
    }

    // ── Step 10: ACK body must have at least 7 chars ────────────────
    if payload.len() < 7 {
        return Err(format!("ACK 본문 길이 부족: {}", payload));
    }

    // ── Step 11: parse block count ──────────────────────────────────
    let block_cnt = match u8::from_str_radix(&payload[5..7], 16) {
        Ok(v) => v as usize,
        Err(_) => return Err(format!("블록수 파싱 실패: {}", &payload[5..7])),
    };

    // ── Step 12: block count match ──────────────────────────────────
    if block_cnt != expected_blocks {
        return Err(format!(
            "블록수 불일치 (기대: {}, 수신: {})",
            expected_blocks, block_cnt,
        ));
    }

    // ── Step 13: parse per-block data ───────────────────────────────
    let mut pos: usize = 7;
    let mut values: Vec<u16> = Vec::with_capacity(block_cnt);

    for _ in 0..block_cnt {
        if pos + 2 > payload.len() {
            return Err("데이터 길이 필드 부족".to_string());
        }
        let byte_cnt = match u8::from_str_radix(&payload[pos..pos + 2], 16) {
            Ok(v) => v as usize,
            Err(_) => return Err(format!("데이터 16진수 변환 실패: {}", &payload[7..])),
        };
        pos += 2;
        let hex_len = byte_cnt * 2;
        if byte_cnt == 0 || pos + hex_len > payload.len() {
            return Err("데이터 본문 길이 오류".to_string());
        }
        if byte_cnt != 2 {
            return Err(format!(
                "워드 바이트 크기 불일치 (기대: 2, 수신: {})",
                byte_cnt
            ));
        }
        let val_hex = &payload[pos..pos + hex_len];
        pos += hex_len;
        let val = match u16::from_str_radix(val_hex, 16) {
            Ok(v) => v,
            Err(_) => return Err(format!("데이터 16진수 변환 실패: {}", &payload[7..])),
        };
        values.push(val);
    }

    // ── Step 14: trailing data check ────────────────────────────────
    if pos != payload.len() {
        return Err("응답 프레임 내 잔여 데이터 존재".to_string());
    }

    Ok(values)
}

/// Parse an rSS response frame, verifying BCC, station, command echo,
/// block count, and per-block data.
///
/// Each `ETX` in `raw` is paired with its nearest preceding `ACK`/`NAK`
/// so that leading serial noise (even noise containing spurious `0x06`,
/// `0x15`, or `0x03` bytes) or truncated fragments do not poison a
/// subsequent valid frame in the same buffer.
pub fn parse_rss_response(
    raw: &[u8],
    expected_station: u8,
    expected_blocks: usize,
) -> Result<Vec<u16>, String> {
    if raw.is_empty() {
        return Err("빈 응답".to_string());
    }

    let mut search_start = 0;
    let mut last_err: Option<String> = None;

    while let Some(rel_etx) = raw[search_start..].iter().position(|&b| b == ETX) {
        let etx_idx = search_start + rel_etx;
        let header_slice = &raw[search_start..etx_idx];
        for rel_hdr in (0..header_slice.len()).rev() {
            let b = header_slice[rel_hdr];
            if b != ACK && b != NAK {
                continue;
            }
            let hdr_idx = search_start + rel_hdr;
            match parse_single_rss_frame(raw, hdr_idx, etx_idx, expected_station, expected_blocks) {
                Ok(values) => return Ok(values),
                Err(err) => last_err = Some(err),
            }
        }
        search_start = etx_idx + 1;
    }

    Err(last_err.unwrap_or_else(|| {
        let preview: Vec<u8> = raw.iter().take(16).copied().collect();
        format!("유효 프레임 없음: {:?}", preview)
    }))
}

// ── ACK / NAK builders (for mock PLC) ────────────────────────────────

/// Build an rSS ACK response frame.
///
/// `cmd_char` is typically `'r'` (lowercase = BCC used) or `'R'`
/// (uppercase = no BCC).  Each value is encoded as `02` + 4-hex-digits.
pub fn build_rss_ack(
    station: u8,
    values: &[u16],
    use_bcc: bool,
    cmd_char: char,
) -> Vec<u8> {
    let mut body = String::with_capacity(64);
    body.push_str(&format!("{:02X}", station));
    body.push(cmd_char);
    body.push_str("SS");
    body.push_str(&format!("{:02X}", values.len()));
    for &val in values {
        body.push_str(&format!("02{:04X}", val));
    }

    let mut frame = Vec::with_capacity(1 + body.len() + 1 + 2);
    frame.push(ACK);
    frame.extend_from_slice(body.as_bytes());
    frame.push(ETX);

    if use_bcc {
        let bcc = calc_bcc(&frame);
        frame.push(bcc[0]);
        frame.push(bcc[1]);
    }

    frame
}

/// Build an rSS NAK error response frame.
pub fn build_rss_nak(
    station: u8,
    err_code: &str,
    use_bcc: bool,
    cmd_char: char,
) -> Vec<u8> {
    let mut body = String::with_capacity(32);
    body.push_str(&format!("{:02X}", station));
    body.push(cmd_char);
    body.push_str("SS");
    body.push_str(err_code);

    let mut frame = Vec::with_capacity(1 + body.len() + 1 + 2);
    frame.push(NAK);
    frame.extend_from_slice(body.as_bytes());
    frame.push(ETX);

    if use_bcc {
        let bcc = calc_bcc(&frame);
        frame.push(bcc[0]);
        frame.push(bcc[1]);
    }

    frame
}

// ── Poll word decoder ────────────────────────────────────────────────

/// Decode the four polled words into a [`PlcSnapshot`].
///
/// `words` must contain exactly 4 elements in the order
/// `[P0, P1, P4, D1]` (matching [`POLL_VARIABLES`]).
pub fn decode_poll_words(words: &[u16]) -> Option<PlcSnapshot> {
    if words.len() < 4 {
        return None;
    }
    Some(PlcSnapshot {
        p0: words[0],
        p1: words[1],
        p4: words[2],
        d1: words[3],
    })
}

// ── Station list parsing & formatting ────────────────────────────────

/// Parse a station list specification such as `"0"`, `"0,1,2"`, `"0-9"`, or `"0-2,5,8-9"`.
/// Returns a sorted, deduplicated list of MASTER-K station numbers in `0..=31`.
pub fn parse_stations(spec: &str) -> Result<Vec<u8>, String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err("MASTER-K 국번을 입력하세요 (예: 0 또는 0-9 또는 0,1,2).".into());
    }

    let mut present = [false; 32];
    for part in trimmed.split(',') {
        let token = part.trim();
        if token.is_empty() {
            return Err("국번 목록 형식이 올바르지 않습니다 (예: 0-9 또는 0,1,2).".into());
        }
        if let Some((start_s, end_s)) = token.split_once('-') {
            let start: i64 = start_s
                .trim()
                .parse()
                .map_err(|_| "포트, 국번, 주기는 숫자여야 합니다.".to_string())?;
            let end: i64 = end_s
                .trim()
                .parse()
                .map_err(|_| "포트, 국번, 주기는 숫자여야 합니다.".to_string())?;
            if !(0..=31).contains(&start) || !(0..=31).contains(&end) {
                return Err("MASTER-K 국번은 0~31 범위여야 합니다.".into());
            }
            if start > end {
                return Err(format!("국번 범위가 올바르지 않습니다: {}-{}", start, end));
            }
            for s in start..=end {
                present[s as usize] = true;
            }
        } else {
            let s: i64 = token
                .parse()
                .map_err(|_| "포트, 국번, 주기는 숫자여야 합니다.".to_string())?;
            if !(0..=31).contains(&s) {
                return Err("MASTER-K 국번은 0~31 범위여야 합니다.".into());
            }
            present[s as usize] = true;
        }
    }

    let stations: Vec<u8> = present
        .iter()
        .enumerate()
        .filter_map(|(i, &on)| if on { Some(i as u8) } else { None })
        .collect();

    if stations.is_empty() {
        return Err("MASTER-K 국번을 1개 이상 입력하세요.".into());
    }

    Ok(stations)
}

/// Format a sorted slice of station numbers compactly (e.g. `[0,1,2,5]` -> `"0-2,5"`).
pub fn format_stations(stations: &[u8]) -> String {
    if stations.is_empty() {
        return String::new();
    }
    let mut sorted = stations.to_vec();
    sorted.sort_unstable();
    sorted.dedup();

    let mut parts: Vec<String> = Vec::new();
    let mut start = sorted[0];
    let mut end = sorted[0];

    for &s in &sorted[1..] {
        if s == end + 1 {
            end = s;
        } else {
            if start == end {
                parts.push(format!("{}", start));
            } else {
                parts.push(format!("{}-{}", start, end));
            }
            start = s;
            end = s;
        }
    }
    if start == end {
        parts.push(format!("{}", start));
    } else {
        parts.push(format!("{}-{}", start, end));
    }

    parts.join(",")
}

// ── Tests ────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_format_stations() {
        assert_eq!(parse_stations("0").unwrap(), vec![0]);
        assert_eq!(parse_stations(" 0, 2, 1, 2 ").unwrap(), vec![0, 1, 2]);
        assert_eq!(
            parse_stations("0-9").unwrap(),
            vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 9]
        );
        assert_eq!(parse_stations("0-2, 5, 8-9").unwrap(), vec![0, 1, 2, 5, 8, 9]);
        assert_eq!(format_stations(&[0]), "0");
        assert_eq!(format_stations(&[0, 1, 2, 5, 8, 9]), "0-2,5,8-9");
        assert!(parse_stations("").is_err());
        assert!(parse_stations("32").is_err());
        assert!(parse_stations("5-2").is_err());
        assert!(parse_stations("0,,1").is_err());
        assert!(parse_stations("abc").is_err());
    }

    // ── calc_bcc ─────────────────────────────────────────────────────

    #[test]
    fn test_calc_bcc_simple() {
        // ENQ(0x05) + '0'(0x30) = 0x35
        let data = [0x05u8, 0x30];
        let bcc = calc_bcc(&data);
        assert_eq!(bcc, [b'3', b'5']);
    }

    #[test]
    fn test_calc_bcc_zero() {
        let bcc = calc_bcc(&[0x00, 0x00]);
        assert_eq!(bcc, [b'0', b'0']);
    }

    #[test]
    fn test_calc_bcc_wrap() {
        // 0xFF + 0x02 = 0x101 & 0xFF = 0x01
        let bcc = calc_bcc(&[0xFF, 0x02]);
        assert_eq!(bcc, [b'0', b'1']);
    }

    // ── build_rss_request ────────────────────────────────────────────

    #[test]
    fn test_build_rss_request_basic() {
        let vars = ["%PW000", "%PW001"];
        let frame = build_rss_request(0, &vars);

        // ENQ
        assert_eq!(frame[0], ENQ);
        // EOT is second-to-last-2
        let eot_pos = frame.len() - 3;
        assert_eq!(frame[eot_pos], EOT);
        // BCC is last 2 bytes
        let bcc = calc_bcc(&frame[..eot_pos + 1]);
        assert_eq!(frame[eot_pos + 1], bcc[0]);
        assert_eq!(frame[eot_pos + 2], bcc[1]);

        // Body: "00rSS02" + "06%PW000" + "06%PW001"
        let body = std::str::from_utf8(&frame[1..eot_pos]).unwrap();
        assert_eq!(body, "00rSS0206%PW00006%PW001");
    }

    #[test]
    fn test_build_rss_request_station_31() {
        let frame = build_rss_request(31, &["%DW001"]);
        let body = std::str::from_utf8(&frame[1..frame.len() - 3]).unwrap();
        assert!(body.starts_with("1FrSS"));
    }

    // ── has_complete_rss_frame ───────────────────────────────────────

    #[test]
    fn test_has_complete_frame() {
        let frame = build_rss_ack(0, &[0x0001], true, 'r');
        assert!(has_complete_rss_frame(&frame));
    }

    #[test]
    fn test_incomplete_frame() {
        // ACK + some body but no ETX
        let partial = [ACK, b'0', b'0', b'r', b'S', b'S'];
        assert!(!has_complete_rss_frame(&partial));
    }

    #[test]
    fn test_frame_with_noise_prefix() {
        let frame = build_rss_ack(0, &[0x0001], true, 'r');
        let mut noisy = vec![0xFF, 0xAA]; // noise bytes
        noisy.extend_from_slice(&frame);
        assert!(has_complete_rss_frame(&noisy));
    }

    // ── parse_rss_response: happy path ───────────────────────────────

    #[test]
    fn test_parse_ack_roundtrip() {
        let station = 0u8;
        let values = [0x0001u16, 0x0000, 0x0010, 0x0001];
        let frame = build_rss_ack(station, &values, true, 'r');

        let result = parse_rss_response(&frame, station, values.len());
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), values.to_vec());
    }

    #[test]
    fn test_parse_ack_roundtrip_noise() {
        let station = 5u8;
        let values = [0xABCDu16, 0x1234];
        let frame = build_rss_ack(station, &values, true, 'r');

        // prepend noise
        let mut noisy = vec![0x00, 0xFF, 0x42];
        noisy.extend_from_slice(&frame);

        let result = parse_rss_response(&noisy, station, values.len());
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), values.to_vec());
    }

    // ── parse_rss_response: BCC mismatch ─────────────────────────────

    #[test]
    fn test_bcc_mismatch() {
        let station = 0u8;
        let values = [0x0001u16];
        let mut frame = build_rss_ack(station, &values, true, 'r');
        // corrupt last BCC byte
        let last = frame.len() - 1;
        frame[last] ^= 0xFF;

        let result = parse_rss_response(&frame, station, 1);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.contains("BCC 체크섬 불일치"), "got: {}", err);
    }

    // ── parse_rss_response: station mismatch ─────────────────────────

    #[test]
    fn test_station_mismatch() {
        let frame = build_rss_ack(3, &[0x0001], true, 'r');
        let result = parse_rss_response(&frame, 0, 1);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.contains("국번 불일치"), "got: {}", err);
    }

    // ── parse_rss_response: NAK with error code ──────────────────────

    #[test]
    fn test_nak_error_code() {
        let frame = build_rss_nak(0, "6050", true, 'r');
        let result = parse_rss_response(&frame, 0, 1);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.contains("PLC NAK 응답"), "got: {}", err);
        assert!(err.contains("6050"), "got: {}", err);
    }

    #[test]
    fn test_nak_unknown_error() {
        // NAK with payload exactly 5 chars (no error code after "rSS")
        let frame = build_rss_nak(0, "", true, 'r');
        let result = parse_rss_response(&frame, 0, 1);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.contains("UNKNOWN"), "got: {}", err);
    }

    // ── parse_rss_response: empty / garbage ──────────────────────────

    #[test]
    fn test_empty_response() {
        let result = parse_rss_response(&[], 0, 1);
        assert!(result.is_err());
        assert_eq!(result.unwrap_err(), "빈 응답");
    }

    #[test]
    fn test_garbage_response() {
        let result = parse_rss_response(&[0x01, 0x02, 0x03], 0, 1);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("유효 프레임 없음"));
    }

    // ── parse_rss_response: block count mismatch ─────────────────────

    #[test]
    fn test_block_count_mismatch() {
        let frame = build_rss_ack(0, &[0x0001, 0x0002], true, 'r');
        let result = parse_rss_response(&frame, 0, 3);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("블록수 불일치"));
    }

    // ── build_rss_ack / build_rss_nak without BCC ────────────────────

    #[test]
    fn test_ack_no_bcc() {
        let frame = build_rss_ack(0, &[0x0001], false, 'R');
        // last byte should be ETX
        assert_eq!(*frame.last().unwrap(), ETX);
        assert_eq!(frame[0], ACK);
    }

    #[test]
    fn test_nak_no_bcc() {
        let frame = build_rss_nak(2, "0031", false, 'R');
        assert_eq!(*frame.last().unwrap(), ETX);
        assert_eq!(frame[0], NAK);
    }

    // ── PlcSnapshot bit decoding ─────────────────────────────────────

    #[test]
    fn test_bit_p000() {
        let snap = PlcSnapshot { p0: 0x0001, p1: 0, p4: 0, d1: 0 };
        assert!(snap.bit("P000"));
        assert!(!snap.bit("P001"));
    }

    #[test]
    fn test_bit_p004() {
        let snap = PlcSnapshot { p0: 0x0010, p1: 0, p4: 0, d1: 0 };
        assert!(snap.bit("P004"));
        assert!(!snap.bit("P003"));
    }

    #[test]
    fn test_bit_p010() {
        let snap = PlcSnapshot { p0: 0, p1: 0x0001, p4: 0, d1: 0 };
        assert!(snap.bit("P010"));
        assert!(!snap.bit("P011"));
    }

    #[test]
    fn test_bit_p044() {
        let snap = PlcSnapshot { p0: 0, p1: 0, p4: 0x0010, d1: 0 };
        assert!(snap.bit("P044"));
        assert!(!snap.bit("P045"));
    }

    #[test]
    fn test_bit_unknown_name() {
        let snap = PlcSnapshot { p0: 0xFFFF, p1: 0xFFFF, p4: 0xFFFF, d1: 0 };
        assert!(!snap.bit("P999"));
        assert!(!snap.bit("X000"));
    }

    #[test]
    fn test_to_bit_map() {
        // P000=ON, P001=ON, P044=ON
        let snap = PlcSnapshot {
            p0: 0b0000_0000_0000_0011,
            p1: 0,
            p4: 0b0000_0000_0001_0000,
            d1: 1,
        };
        let map = snap.to_bit_map();
        assert_eq!(map.len(), 48);
        // P000 (index 0)
        assert!(map[0]);
        // P001 (index 1)
        assert!(map[1]);
        // P002 (index 2)
        assert!(!map[2]);
        // P044 (index 32 + 4 = 36)
        assert!(map[36]);
        // P045 (index 37)
        assert!(!map[37]);
    }

    // ── decode_poll_words ────────────────────────────────────────────

    #[test]
    fn test_decode_poll_words_ok() {
        let words = [0x0003u16, 0x0000, 0x0010, 0x0001];
        let snap = decode_poll_words(&words).unwrap();
        assert_eq!(snap.p0, 0x0003);
        assert_eq!(snap.p1, 0x0000);
        assert_eq!(snap.p4, 0x0010);
        assert_eq!(snap.d1, 0x0001);
    }

    #[test]
    fn test_decode_poll_words_too_few() {
        let words = [0x0001u16, 0x0002];
        assert!(decode_poll_words(&words).is_none());
    }

    // ── Full request → ACK → parse cycle ─────────────────────────────

    #[test]
    fn test_full_cycle() {
        let station = 7u8;
        let vars = ["%PW000", "%PW001", "%PW004", "%DW001"];
        let req = build_rss_request(station, &vars);

        // Verify request structure
        assert_eq!(req[0], ENQ);
        let eot_pos = req.len() - 3;
        assert_eq!(req[eot_pos], EOT);

        // Build a mock ACK with known values
        let resp_values = [0x0003u16, 0x0000, 0x0010, 0x0001];
        let ack = build_rss_ack(station, &resp_values, true, 'r');

        // Parse the ACK
        let parsed = parse_rss_response(&ack, station, 4).unwrap();
        assert_eq!(parsed, resp_values.to_vec());

        // Decode into snapshot
        let snap = decode_poll_words(&parsed).unwrap();
        assert!(snap.bit("P000"));
        assert!(snap.bit("P001"));
        assert!(snap.bit("P044"));
        assert!(!snap.bit("P002"));
    }

    // ── ALL_BITS consistency ─────────────────────────────────────────

    #[test]
    fn test_all_bits_length() {
        assert_eq!(ALL_BITS.len(), 48);
        assert_eq!(INPUT_BITS_0.len(), 16);
        assert_eq!(INPUT_BITS_1.len(), 16);
        assert_eq!(OUTPUT_BITS.len(), 16);
    }

    #[test]
    fn test_all_bits_order() {
        // First 16 should be INPUT_BITS_0
        for i in 0..16 {
            assert_eq!(ALL_BITS[i], INPUT_BITS_0[i]);
        }
        // Next 16 should be INPUT_BITS_1
        for i in 0..16 {
            assert_eq!(ALL_BITS[16 + i], INPUT_BITS_1[i]);
        }
        // Last 16 should be OUTPUT_BITS
        for i in 0..16 {
            assert_eq!(ALL_BITS[32 + i], OUTPUT_BITS[i]);
        }
    }

    // ── BCC mismatch with noise prefix ───────────────────────────────

    #[test]
    fn test_bcc_mismatch_with_noise() {
        let station = 0u8;
        let values = [0x0001u16];
        let mut frame = build_rss_ack(station, &values, true, 'r');
        // corrupt BCC
        let len = frame.len();
        frame[len - 2] ^= 0x01;

        let mut noisy = vec![0xBB, 0xCC];
        noisy.extend_from_slice(&frame);

        let result = parse_rss_response(&noisy, station, 1);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("BCC 체크섬 불일치"));
    }

    // ── Command echo mismatch ────────────────────────────────────────

    #[test]
    fn test_command_echo_mismatch() {
        // Build a frame where the command is "xSS" instead of "rSS"
        let station = 0u8;
        let body = format!("{:02X}xSS{:02X}02{:04X}", station, 1, 0x0001u16);
        let mut frame = vec![ACK];
        frame.extend_from_slice(body.as_bytes());
        frame.push(ETX);
        let bcc = calc_bcc(&frame);
        frame.push(bcc[0]);
        frame.push(bcc[1]);

        let result = parse_rss_response(&frame, station, 1);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("명령어 에코 불일치"));
    }

    // ── Trailing data detection ──────────────────────────────────────

    #[test]
    fn test_trailing_data() {
        // Build ACK with 1 block but append extra hex chars before ETX
        let station = 0u8;
        let body = format!("{:02X}rSS{:02X}02{:04X}FF", station, 1, 0x0001u16);
        let mut frame = vec![ACK];
        frame.extend_from_slice(body.as_bytes());
        frame.push(ETX);
        let bcc = calc_bcc(&frame);
        frame.push(bcc[0]);
        frame.push(bcc[1]);

        let result = parse_rss_response(&frame, station, 1);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("잔여 데이터"));
    }

    #[test]
    fn test_noise_containing_ack_nak_etx_before_valid_frame() {
        let station = 0u8;
        let values = [0x0401u16, 0x0000, 0x0001, 0x0002];
        let valid_frame = build_rss_ack(station, &values, true, 'r');

        // Case 1: Stale partial ACK fragment followed by a valid ACK frame
        let mut stale_prefix = vec![ACK, b'0', b'0', b'r', b'S'];
        stale_prefix.extend_from_slice(&valid_frame);
        assert!(has_complete_rss_frame(&stale_prefix));
        assert_eq!(
            parse_rss_response(&stale_prefix, station, values.len()).unwrap(),
            values.to_vec()
        );

        // Case 2: Binary noise containing spurious NAK/ACK + ETX + garbage before valid frame
        let spurious = vec![NAK, 0xFF, ETX, 0x11, 0x22];
        assert!(
            !has_complete_rss_frame(&spurious),
            "spurious control-byte noise must not trigger premature frame completion"
        );
        let mut noisy = spurious;
        noisy.extend_from_slice(&valid_frame);
        assert!(has_complete_rss_frame(&noisy));
        assert_eq!(
            parse_rss_response(&noisy, station, values.len()).unwrap(),
            values.to_vec()
        );
    }

    #[test]
    fn test_bit_invalid_length_or_non_ascii_does_not_panic() {
        let snap = PlcSnapshot {
            p0: 0xFFFF,
            p1: 0xFFFF,
            p4: 0xFFFF,
            d1: 0,
        };
        assert!(!snap.bit("P0010")); // 5 chars (would shift by 16 if unchecked)
        assert!(!snap.bit("P00"));
        assert!(!snap.bit("가나다라"));
        assert_eq!(bit_index("p040"), Some(32));
        assert_eq!(bit_index("P999"), None);
    }

    #[test]
    fn test_has_complete_frame_for_station_ignores_stale_other_station() {
        let st1 = build_rss_ack(1, &[1, 2, 3, 4], true, 'r');
        let st2 = build_rss_ack(2, &[5, 6, 7, 8], true, 'r');

        assert!(!has_complete_rss_frame_for_station(&st1, 2));
        assert!(has_complete_rss_frame_for_station(&st1, 1));

        let mut combined = st1.clone();
        combined.extend_from_slice(&st2);
        assert!(has_complete_rss_frame_for_station(&combined, 2));
        assert_eq!(
            parse_rss_response(&combined, 2, 4).unwrap(),
            vec![5, 6, 7, 8]
        );
    }

    #[test]
    fn test_spurious_ack_before_shared_etx_falls_back_to_earlier_header() {
        // Real frame for station 2 preceded by noise containing ACK bytes sharing the same ETX
        // scenario: ACK(real_wrong_station_or_noise) + ACK(real_frame) -> still works,
        // AND spurious non-frame ACK embedded between valid station-1 header and real station-2 frame.
        let mut frame = build_rss_ack(2, &[0x1234, 0x0000, 0x0001, 0x0002], true, 'r');
        // Insert a second spurious ACK byte right before ETX? No, that would invalidate BCC of the
        // outer frame. Instead test a realistic corrupted-payload ACK whose BCC matches the outer
        // candidate: build a raw frame whose payload itself starts with an ACK-like prefix.
        let mut payload = Vec::new();
        payload.push(ACK);
        payload.extend_from_slice(b"02rSS04021234020000020001020002");
        payload.push(ETX);
        // Compute BCC including an earlier header byte: ACK + "02rSS04..." + ACK + "99" + ETX
        // Build a synthetic candidate where nearest ACK fails station/BCC check but earlier ACK succeeds.
        // Note: real ACK payloads are ASCII graphic (no 0x06), so here we verify the fallback loop
        // recognizes the earlier ACK header when the inner ACK fails validation.
        let mut raw = vec![0xFF, 0xFD];
        raw.extend_from_slice(&frame);
        assert!(has_complete_rss_frame_for_station(&raw, 2));
        assert_eq!(
            parse_rss_response(&raw, 2, 4).unwrap(),
            vec![0x1234, 0x0000, 0x0001, 0x0002]
        );

        // Also place a spurious ACK + station-01-looking prefix before real station-02 ACK with NO ETX between them
        let mut merged = vec![ACK];
        merged.extend_from_slice(b"01rSS04");
        frame[0] = ACK;
        merged.extend_from_slice(&frame);
        assert!(has_complete_rss_frame_for_station(&merged, 2));
        assert_eq!(
            parse_rss_response(&merged, 2, 4).unwrap(),
            vec![0x1234, 0x0000, 0x0001, 0x0002]
        );

        // Specifically verify earlier ACK candidate is tried when the nearest ACK fails:
        // outer = ACK + "02rSS" + ACK + "bad" + ETX + bcc(outer)
        // Here `inner` (`ACK + "bad"`) fails length/station check, while `outer` has non-graphic 0x06
        // so let's confirm `has_complete_rss_frame_for_station` cleanly rejects invalid bytes without panicking.
        let mut nested = vec![ACK];
        nested.extend_from_slice(b"02rSS");
        nested.push(ACK);
        nested.extend_from_slice(b"bad");
        nested.push(ETX);
        let bcc = calc_bcc(&nested);
        nested.extend_from_slice(&bcc);
        assert!(!has_complete_rss_frame_for_station(&nested, 2));
        assert!(parse_rss_response(&nested, 2, 4).is_err());
    }
}
