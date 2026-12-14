# USR-W610 셋팅 및 PC 테스트 가이드

공장 PLC에 연결하기 전, 집/사무실 PC에서 **USR-W610**을 설정하고 통신 정상 여부를 단계별로 검증하는 방법입니다.

---

## 1. USR-W610 초기 연결 및 Wi-Fi 설정

### 1) 전원 인가 및 LED 확인
1. USR-W610에 안테나와 **DC 5V** 전원을 연결합니다.
2. 본체 LED 상태를 확인합니다.
   - **Power**: 점등 (전원 정상)
   - **Work**: 약 2초 간격으로 깜빡임 (모듈 정상 작동)

### 2) 초기 웹 설정 페이지 접속 (AP 모드)
1. PC 와이파이 목록에서 **`USR-W610_xxxx`** 에 연결합니다.
2. 브라우저 주소창에 기본 IP **`http://10.10.100.254`** 를 입력해 로그인합니다.
   - 기본 아이디/비밀번호: `admin` / `admin`

### 3) 공유기 연결 설정 (STA 모드)
1. 네트워크 모드를 **`STA`** (또는 `AP+STA`)로 설정합니다.
2. 사용할 공유기의 **2.4GHz Wi-Fi 이름(SSID)**과 비밀번호를 입력하고 저장 후 **재부팅**합니다.
   > **주의**: USR-W610은 **2.4GHz(802.11b/g/n)만 지원**하며, 5GHz 와이파이에는 연결되지 않습니다.

### 4) 재부팅 후 새 IP 찾기
- `STA` 모드로 변경하면 더 이상 `USR-W610_xxxx` 와이파이가 목록에 뜨지 않는 것이 정상입니다.
- 본체의 **`Link` LED가 켜져 있으면** 공유기에 정상 연결된 것입니다.
- PC도 같은 공유기에 연결한 뒤, 공유기 관리자 페이지의 **연결된 기기(DHCP 할당 목록)**에서 `USR-W610`에 할당된 IP(예: `192.168.0.24`)를 확인합니다.
  - *(팁)* 재부팅 시 IP가 바뀌지 않도록 공유기 설정에서 해당 MAC 주소에 **고정 IP**를 할당해 두는 것을 권장합니다.
- **웹 설정 페이지 재접속**: 브라우저에 포트 번호 없이 **`http://192.168.0.24`** 를 입력합니다.
  - *(`:8899`는 웹페이지가 아닌 시리얼 데이터용 Raw TCP 포트이므로 브라우저로 열리지 않습니다.)*

---

## 2. USR-W610 통신 파라미터 설정

웹 설정 페이지(`http://192.168.0.24`)에서 아래 항목을 맞춥니다.

| 항목 | 설정값 | 비고 |
| :--- | :--- | :--- |
| **Work Mode** | `Transparent` (투명 전송 모드) | 기본값 |
| **Socket A** | `TCP Server` / Port **`8899`** | 메인 PC 프로그램이 접속할 포트 |
| **Baud Rate** | 집 테스트: `9600` / 공장 PLC: **`19200`** | 연결할 대상(PC 또는 PLC)과 반드시 일치 |
| **Data / Parity / Stop** | `8` / `None` / `1` | 8N1 |
| **Flow Control** | **`NFC`** (No flow control) | 하드웨어 흐름 제어 사용 안 함 |

---

## 3. 빌드 (Rust / Cargo)

프로젝트 루트(`cutting_timer_rs/`)에서 아래 명령으로 릴리즈 빌드를 수행합니다.

```powershell
cargo build --release
```

빌드가 완료되면 실행 파일은 `target/release/` 폴더에 생성됩니다.

| 실행 파일 | 역할 |
| :--- | :--- |
| `cutting_timer.exe` | 메인 절단 타이머 모니터링 프로그램 |
| `mock_plc.exe` | 모의 PLC 시뮬레이터 (실제 하드웨어 없이 테스트용) |

---

## 4. PC에서 단계별 테스트 방법

### 0단계: 하드웨어 없이 로컬 TCP 루프백 테스트 (mock_plc.exe)

실제 USR-W610이나 USB-to-RS232 케이블이 없어도, **`mock_plc.exe`가 TCP 서버로 동작**하여 소프트웨어 파이프라인 전체를 먼저 검증할 수 있습니다.

1. **PowerShell 창 1 (모의 PLC 실행)**:
   ```powershell
   .\target\release\mock_plc.exe --tcp 8899
   ```
   *(※ `--tcp 8899` 옵션은 시리얼 포트 대신 로컬 TCP 포트 `8899`에서 대기하며, USR-W610과 동일한 프로토콜로 입출력 데이터를 송수신합니다.)*

2. **PowerShell 창 2 (메인 타이머 실행)**:
   ```powershell
   .\target\release\cutting_timer.exe
   ```
   - 타이머 프로그램의 연결 대상 주소로 **`127.0.0.1:8899`** 를 입력합니다.
3. `cutting_timer.exe` 화면에서 **`모니터링 시작`**을 클릭하면, 입출력 인디케이터(`P000~P01F` 초록, `P040~P04F` 주황)와 `D0001` 스텝이 실시간으로 변하면서 약 3.2초 간격으로 절단 시간이 자동 측정·저장됩니다.
4. 이 테스트가 통과하면 다음 단계에서 실제 하드웨어 연동을 진행합니다.

---

### 1단계: TCP 포트 개방 확인 (PowerShell)
Windows PowerShell에서 W610의 데이터 포트(`8899`)가 열려 있는지 확인합니다.
```powershell
Test-NetConnection 192.168.0.24 -Port 8899
```
- 결과에 **`TcpTestSucceeded : True`** 가 나오면 네트워크 연결은 정상입니다.

---

### 2단계: 루프백 테스트 (USB-RS232 케이블 없을 때)
1. USR-W610의 9핀 RS-232 포트에서 **2번 핀(RXD)과 3번 핀(TXD)**을 전선이나 클립으로 연결(쇼트)합니다.
2. PowerShell에 아래 코드를 붙여넣어 실행합니다.
   ```powershell
   $client = New-Object System.Net.Sockets.TcpClient("192.168.0.24", 8899)
   $stream = $client.GetStream()
   $stream.ReadTimeout = 2000
   $bytes = [System.Text.Encoding]::ASCII.GetBytes("HELLO_W610`r`n")
   $stream.Write($bytes, 0, $bytes.Length)
   $buf = New-Object byte[] 1024
   try {
       $read = $stream.Read($buf, 0, $buf.Length)
       Write-Host "수신된 데이터:" ([System.Text.Encoding]::ASCII.GetString($buf, 0, $read))
   } catch {
       Write-Host "응답 없음 (2-3번 핀 쇼트 여부 확인)"
   }
   $client.Close()
   ```
3. W610의 `TXD`, `RXD` LED가 깜빡이고 **`수신된 데이터: HELLO_W610`** 이 출력되면 W610 Wi-Fi ↔ RS-232 하드웨어가 정상입니다.

---

### 3단계: USB-to-RS232 케이블 양방향 테스트 (PuTTY 2개 사용)
2단계에서 꽂았던 2-3번 핀 쇼트선을 제거하고, PC와 W610을 RS-232 케이블로 연결한 뒤 진행합니다.

1. **장치 관리자 → 포트(COM & LPT)**에서 COM 포트 번호(예: `COM3`)를 확인합니다.
2. **PuTTY 창 1 (시리얼 쪽)** 실행:
   - Connection type: **`Serial`**
   - Serial line: `COM3`, Speed: `9600` (W610 설정과 동일하게)
   - 왼쪽 메뉴 `Connection → Serial → Flow control`을 **`None`**으로 설정 후 **Open**
3. **PuTTY 창 2 (네트워크 쪽)** 실행:
   - Connection type: **`Other:` → `Raw`** 선택 *(※ SSH/Telnet 아님)*
   - Host Name: `192.168.0.24`, Port: `8899` → **Open**
4. 한쪽 창에서 글자를 치면 반대쪽 창에 그대로 출력되는지 확인합니다.

---

### 4단계: 모의 PLC 시뮬레이터 연동 테스트
열려 있는 PuTTY 창을 모두 닫고(`COM3` 점유 해제), 실제 타이머 프로그램과 통신을 테스트합니다.

1. **PowerShell 창 1 (모의 PLC 실행)**:
   ```powershell
   cargo run --bin mock_plc -- --port COM3 --baud 9600 --station 0
   ```
   *(※ W610 시리얼 속도를 공장용 `19200`으로 바꾼 상태라면 `--baud 19200`으로 실행하세요.)*
2. **PowerShell 창 2 (메인 타이머 실행)**:
   ```powershell
   cargo run --release --bin cutting_timer
   ```
3. `cutting_timer.exe` 화면에서 **`모니터링 시작`**을 클릭하면, 입출력 인디케이터(`P000~P01F` 초록, `P040~P04F` 주황)와 `D0001` 스텝이 실시간으로 변하면서 약 3.2초 간격으로 절단 시간이 자동 측정·저장됩니다.

---

## 5. 문제 해결 및 운영 참고사항 (트러블슈팅)

- **`COM3` 포트 액세스 거부(`UnauthorizedAccessException`)가 뜰 때**:
  - PuTTY 등 다른 시리얼 프로그램이 포트를 잡고 있는지 확인 후 종료합니다.
  - 모든 프로그램을 닫았는데도 오류가 나면 **PC에 꽂힌 USB-to-RS232 케이블을 뺐다가 2~3초 뒤 다시 꽂아** 드라이버 핸들을 초기화하세요.
- **엑셀로 `cutting_log.csv`를 열어둔 상태에서 절단이 진행될 때**:
  - Windows 엑셀의 파일 잠금 때문에 즉시 쓰기가 막히더라도 `cutting_timer.exe`가 측정 기록을 메모리 대기열에 보관하며, **엑셀을 닫으면 5초 이내에 자동으로 기록이 반영**됩니다. (엑셀을 닫지 않은 채 프로그램을 종료해도 `cutting_log_backup.csv`에 백업됩니다.)
- **Wi-Fi나 USR-W610 전원이 잠시 끊겼을 때**:
  - 사용자가 `중지`를 누르지 않았다면 `cutting_timer.exe`가 `재연결 대기...` 상태로 전환되어 **3초마다 자동으로 재연결**을 시도합니다.
- **설정을 잘못해서 W610 웹 페이지에 접속할 수 없을 때**:
  - 전원이 켜진 상태에서 W610 안테나/이더넷 포트 옆의 **`Reload` 버튼**을 3~5초 이상 길게 누르면 공장 초기화되어 다시 `USR-W610_xxxx` (`10.10.100.254`)로 복귀합니다.
- **`cargo build --release` 후 `target/release/` 폴더에 실행 파일이 없을 때**:
  - `Cargo.toml`의 `[[bin]]` 섹션에 `name = "cutting_timer"` 및 `name = "mock_plc"`가 올바르게 선언되어 있는지 확인합니다.
  - 재빌드: `cargo build --release` (또는 전체 정리 후 빌드: `cargo clean && cargo build --release`)