## 프로젝트 요약: MASTER-K PLC + USR-W610 절단 시간 측정기 (Rust)

### 1. 목표
- 공장 설비 내 LS산전 PLC(`MASTER-K80S K7M-DR40S`, `MASTER-K120S K7M-DR40U`)의 절단 시작/종료 신호를 `USR-W610`(RS-232 ↔ Wi-Fi)으로 수신하여, 메인 PC에서 실시간 입출력 모니터링 및 절단 시간 자동 측정·CSV 기록.

### 2. 저장소 및 코드 위치
- **로컬 경로**: `C:\Users\judy1\.gemini\antigravity\scratch\cutting_timer_rs`
- **GitHub (Public)**: `https://github.com/judy1467/master-k80s-cutting-timer-rs` (`main`)
- **주요 파일**:
  - `src/main.rs`: `eframe`/`egui` 기반 GUI 메인 프로그램. **LS산전 전용 프로토콜(`rSS`)**로 `%PW000`(P000~P00F), `%PW001`(P010~P01F), `%PW004`(P040~P04F), `%DW001`(D0001) 4개 블록을 주기적으로 폴링. `BCC`/국번 검증, 타임아웃 소켓 드레인, 3초 자동 재연결, UI에서 시작/종료 접점·에지 선택, `cutting_log.csv` 자동 저장(엑셀 잠금 대비 대기열/백업) 구현.
  - `src/protocol.rs`: `rSS` 프로토콜 패킷 조립·파싱, `BCC` 계산, 국번 검증.
  - `src/poller.rs`: 4개 블록 순차 폴링 루프, 타임아웃 감지 및 소켓 드레인, 3초 자동 재연결 로직.
  - `src/timer.rs`: 절단 시작/종료 접점 감지, 에지(상승/하강) 선택, 절단 시간 측정.
  - `src/csv_logger.rs`: `cutting_log.csv` 기록, 엑셀 잠금 대비 대기열·백업 처리.
  - `src/bin/mock_plc.rs`: 로컬 테스트용 모의 PLC 시뮬레이터 (`serialport` 크레이트 사용, `--tcp` 플래그로 TCP 서버 모드 지원, `--port`, `--baud`, `--station` 옵션).
  - **단일 실행 파일**: `cutting_timer.exe` (메인 프로그램), `mock_plc.exe` (시뮬레이터) — `cargo build --release`로 생성, 런타임 의존성 불필요.
  - `README.md`, `USR-W610_SETUP_AND_TEST.md`, `Cargo.toml`.

### 3. 집 사전 테스트 결과 (완료)
- `PC(USB-to-RS232, COM3) ↔ 직렬(1:1) 케이블 ↔ USR-W610 ↔ Wi-Fi ↔ cutting_timer.exe` 양방향 통신 및 타이머 동작 검증 완료.
- **확인된 하드웨어 특성**:
  - USR-W610 RS-232 포트는 **Male(수형)**이며, 직렬 케이블로 PC와 통신이 되었으므로 **2번=TXD, 3번=RXD (DCE 핀배열)**임.
  - 테스트 후 공장 세팅을 위해 USR-W610을 `Load Default`로 공장 초기화 완료 (`USR-W610_xxxx` AP 모드, `10.10.100.254`).

### 4. 공장 PLC(`14번 컷팅기`) 분석 결과
- **통신 파라미터**: 기존 `금지` → `허용`으로 변경 가능. `자국번: 0`, `19200 bps`, `8N1`, **`전용 - 슬레이브`**. (공장 기계가 모두 K80/K120 시리즈라 Modbus 대신 LS 전용 프로토콜 `rSS` 채택)
- **래더 구조**: `0~364` 스텝이 실제 동작(`D0001` 1→2→3→4→5→1 순환, 입력 `P000~P011`, 출력 `P040~P04E` 사용). 코멘트가 없어 현장에서 `cutting_timer.exe` 모니터 불빛을 보고 절단 시작/종료 접점을 지정할 예정.

### 5. 다음 할 일 (공장 현장 테스트)
1. **`MASTER-K120S 표준형 (K7M-DR40U)` 1차 테스트 (전용 3선 케이블 + 전면 Cnet 스위치 ON)**:
   - K120S 표준형(`K7M-DR40U`) 역시 내장 Cnet(`Ch0`)은 `4(RXD2), 7(TXD2), 5(SG)`번 핀을 사용하므로 `DB9 무납땜 단자대(수형 1, 암형 1)`로 `PLC 4↔W610 2`, `PLC 7↔W610 3`, `PLC 5↔W610 5` 결선 + 본체 전면 **`Cnet` 스위치 `ON`** 필요.
   - KGLWIN `통신Ch0`: `통신: 허용`, `19200`, `8N1`, `자국번 0`, `전용 - 슬레이브` 설정 후 PLC 쓰기.
   - USR-W610: 공장 2.4GHz Wi-Fi(STA) 연결, 시리얼 `19200, 8, None, 1, NFC`, `Transparent / TCP Server(8899)`.
   - `cutting_timer.exe` 실행 후 실시간 접점 확인 및 시작/종료 신호 설정.
2. **`MASTER-K80S (K7M-DR40S)` 2차 적용 (동일한 3선 케이블 재사용)**:
   - K80S도 동일한 `4(RXD2), 7(TXD2), 5(SG)` 핀배열이므로 위 3선 케이블 그대로 연결 + PLC 본체 `BUILT_IN CNET` 딥스위치 `ON` 필요.

### 6. 빌드 및 실행
```bash
# 릴리즈 빌드 (단일 exe 생성)
cargo build --release

# 메인 프로그램 실행
target\release\cutting_timer.exe

# 모의 PLC 시뮬레이터 (시리얼 포트)
target\release\mock_plc.exe --port COM3 --baud 19200 --station 0

# 모의 PLC 시뮬레이터 (로컬 TCP 서버 모드 — 하드웨어 없이 테스트)
target\release\mock_plc.exe --tcp 8899
```