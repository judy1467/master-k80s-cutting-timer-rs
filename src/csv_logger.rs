use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub const CSV_HEADERS: [&str; 4] = ["회차", "시작 시각", "종료 시각", "절단 시간(초)"];
pub const UTF8_BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];

#[derive(Debug, Clone, PartialEq)]
pub struct CsvRow {
    pub count: u64,
    pub start_wall: String,
    pub end_wall: String,
    pub elapsed_secs: f64,
}

pub fn default_log_path() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            return dir.join("cutting_log.csv");
        }
    }
    PathBuf::from("cutting_log.csv")
}

pub fn backup_log_path(log_path: &Path) -> PathBuf {
    let mut new_name = log_path
        .file_stem()
        .unwrap_or_default()
        .to_os_string();
    new_name.push("_backup.csv");
    match log_path.parent() {
        Some(dir) => dir.join(new_name),
        None => PathBuf::from(new_name),
    }
}

/// Return the CSV path for a given PLC station.
/// Single-station mode keeps `base_path` unchanged for full backward compatibility.
/// Multi-station mode appends `_stNN` before the extension (e.g. `cutting_log_st00.csv`).
pub fn station_log_path(base_path: &Path, station: u8, is_multi: bool) -> PathBuf {
    if !is_multi {
        return base_path.to_path_buf();
    }
    let stem = base_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("cutting_log");
    let ext = base_path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("csv");
    let file_name = format!("{}_st{:02}.{}", stem, station, ext);
    match base_path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join(file_name),
        _ => PathBuf::from(file_name),
    }
}

fn open_csv_reader(log_path: &Path) -> std::io::Result<csv::Reader<BufReader<File>>> {
    let mut file = File::open(log_path)?;
    let mut bom_buf = [0u8; 3];
    let mut filled = 0usize;
    while filled < 3 {
        match file.read(&mut bom_buf[filled..])? {
            0 => break,
            n => filled += n,
        }
    }
    let has_bom = filled == 3 && bom_buf == UTF8_BOM;
    if has_bom {
        file.seek(SeekFrom::Start(3))?;
    } else {
        file.seek(SeekFrom::Start(0))?;
    }

    Ok(csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .from_reader(BufReader::new(file)))
}

pub fn load_last_cut_count(log_path: &Path) -> u64 {
    let mut csv_reader = match open_csv_reader(log_path) {
        Ok(r) => r,
        Err(_) => return 0,
    };

    let mut max_count: u64 = 0;
    for record in csv_reader.records().flatten() {
        if let Some(first) = record.get(0) {
            if let Ok(val) = first.trim().parse::<u64>() {
                if val > max_count {
                    max_count = val;
                }
            }
        }
    }
    max_count
}

/// Return the highest `count` across both the primary CSV log and any
/// unmerged `_backup.csv` left behind by a previous locked shutdown.
pub fn load_last_cut_count_with_backup(log_path: &Path) -> u64 {
    let main_max = load_last_cut_count(log_path);
    let backup_max = load_last_cut_count(&backup_log_path(log_path));
    main_max.max(backup_max)
}

fn read_data_rows(log_path: &Path) -> std::io::Result<Vec<CsvRow>> {
    let mut csv_reader = open_csv_reader(log_path)?;
    let mut rows = Vec::new();

    for result in csv_reader.records() {
        let record = result?;
        if record.len() < 4 {
            continue;
        }
        let Ok(count) = record[0].trim().parse::<u64>() else {
            continue; // skip header row ("회차")
        };
        let elapsed_secs = record[3].trim().parse::<f64>().unwrap_or(0.0);
        rows.push(CsvRow {
            count,
            start_wall: record[1].to_string(),
            end_wall: record[2].to_string(),
            elapsed_secs,
        });
    }

    Ok(rows)
}

fn write_rows_to_file(log_path: &Path, rows: &[CsvRow]) -> std::io::Result<()> {
    let needs_header = match std::fs::metadata(log_path) {
        Ok(m) => m.len() == 0,
        Err(_) => true, // file does not exist
    };

    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)?;

    if needs_header {
        file.write_all(&UTF8_BOM)?;
    }

    let mut writer = csv::WriterBuilder::new()
        .terminator(csv::Terminator::CRLF)
        .from_writer(&mut file);

    if needs_header {
        writer.write_record(CSV_HEADERS)?;
    }

    for row in rows {
        let count_str = row.count.to_string();
        let elapsed_str = format!("{:.2}", row.elapsed_secs);
        writer.write_record([
            count_str.as_str(),
            row.start_wall.as_str(),
            row.end_wall.as_str(),
            elapsed_str.as_str(),
        ])?;
    }
    writer.flush()?;

    Ok(())
}

pub struct CsvLogger {
    log_path: PathBuf,
    pending_rows: Vec<CsvRow>,
    lock_warned: bool,
    backup_pending: bool,
}

impl CsvLogger {
    pub fn new(log_path: PathBuf) -> Self {
        let backup_pending = backup_log_path(&log_path).exists();
        CsvLogger {
            log_path,
            pending_rows: Vec::new(),
            lock_warned: false,
            backup_pending,
        }
    }

    pub fn log_path(&self) -> &Path {
        &self.log_path
    }

    pub fn pending_len(&self) -> usize {
        self.pending_rows.len()
    }

    /// Return `true` when rows are queued in memory or a `_backup.csv` file is
    /// waiting to be merged into the primary CSV once unlocked.
    pub fn has_pending_work(&self) -> bool {
        !self.pending_rows.is_empty() || self.backup_pending
    }

    /// Merge any leftover `_backup.csv` rows into the primary CSV file if
    /// writable, removing `_backup.csv` once merged. Safe to call repeatedly.
    pub fn recover_backup(&mut self) -> Option<String> {
        let bpath = backup_log_path(&self.log_path);
        if !bpath.exists() {
            self.backup_pending = false;
            return None;
        }

        let backup_rows = match read_data_rows(&bpath) {
            Ok(rows) => rows,
            Err(_) => {
                self.backup_pending = true;
                return None;
            }
        };

        if backup_rows.is_empty() {
            let _ = std::fs::remove_file(&bpath);
            self.backup_pending = false;
            return None;
        }

        // Deduplicate against rows already present in main CSV (idempotent recovery)
        let existing_keys: HashSet<(u64, String, String)> = read_data_rows(&self.log_path)
            .unwrap_or_default()
            .into_iter()
            .map(|r| (r.count, r.start_wall, r.end_wall))
            .collect();

        let rows_to_merge: Vec<CsvRow> = backup_rows
            .into_iter()
            .filter(|r| {
                !existing_keys.contains(&(r.count, r.start_wall.clone(), r.end_wall.clone()))
            })
            .collect();

        if rows_to_merge.is_empty() {
            if std::fs::remove_file(&bpath).is_ok() {
                self.backup_pending = false;
            }
            return None;
        }

        match write_rows_to_file(&self.log_path, &rows_to_merge) {
            Ok(()) => {
                let merged_cnt = rows_to_merge.len();
                if std::fs::remove_file(&bpath).is_ok() {
                    self.backup_pending = false;
                }
                Some(format!(
                    "이전 종료 시 백업된 CSV 기록 {}건을 본 파일로 병합 완료",
                    merged_cnt
                ))
            }
            Err(_) => {
                self.backup_pending = true;
                if !self.lock_warned {
                    self.lock_warned = true;
                    Some(
                        "백업 CSV 파일 감지됨 — 본 파일 잠금 해제(엑셀 종료) 시 자동 병합됩니다"
                            .to_string(),
                    )
                } else {
                    None
                }
            }
        }
    }

    pub fn enqueue_and_flush(&mut self, row: CsvRow) -> Option<String> {
        self.pending_rows.push(row);
        self.flush()
    }

    pub fn flush(&mut self) -> Option<String> {
        let mut status_msgs: Vec<String> = Vec::new();

        if self.backup_pending {
            if let Some(msg) = self.recover_backup() {
                status_msgs.push(msg);
            }
            // If backup merge failed because main file is still locked, skip main write too
            if self.backup_pending && self.pending_rows.is_empty() {
                return if status_msgs.is_empty() {
                    None
                } else {
                    Some(status_msgs.join(" / "))
                };
            }
        }

        if self.pending_rows.is_empty() {
            return if status_msgs.is_empty() {
                None
            } else {
                Some(status_msgs.join(" / "))
            };
        }

        let mut rows_to_write = std::mem::take(&mut self.pending_rows);

        match write_rows_to_file(&self.log_path, &rows_to_write) {
            Ok(()) => {
                let count = rows_to_write.len();
                rows_to_write.clear();
                self.pending_rows = rows_to_write; // preserve heap capacity
                if self.lock_warned {
                    self.lock_warned = false;
                    status_msgs.push(format!("대기 중이던 CSV 기록 {}건 저장 완료", count));
                }
            }
            Err(err) => {
                // Restore pending rows for retry
                self.pending_rows = rows_to_write;
                if !self.lock_warned {
                    self.lock_warned = true;
                    status_msgs.push(format!(
                        "CSV 파일 잠금으로 임시 대기 중 (엑셀 종료 시 자동 저장됩니다): {}",
                        err
                    ));
                }
            }
        }

        if status_msgs.is_empty() {
            None
        } else {
            Some(status_msgs.join(" / "))
        }
    }

    pub fn flush_or_backup(&mut self) {
        let _ = self.flush();
        if !self.pending_rows.is_empty() {
            let bpath = backup_log_path(&self.log_path);
            let mut rows = std::mem::take(&mut self.pending_rows);
            if write_rows_to_file(&bpath, &rows).is_ok() {
                rows.clear();
                self.pending_rows = rows;
                self.backup_pending = true;
            } else {
                // Restore on failure (ignore errors on close)
                self.pending_rows = rows;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_path(name: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(name);
        // Ensure clean state
        let _ = fs::remove_file(&p);
        p
    }

    fn make_row(count: u64, start: &str, end: &str, secs: f64) -> CsvRow {
        CsvRow {
            count,
            start_wall: start.to_string(),
            end_wall: end.to_string(),
            elapsed_secs: secs,
        }
    }

    #[test]
    fn new_file_writes_bom_header_and_crlf_rows() {
        let path = temp_path("csv_logger_test_1.csv");
        let mut logger = CsvLogger::new(path.clone());

        let row1 = make_row(1, "2024-01-01 10:00:00", "2024-01-01 10:00:05", 5.12);
        let row2 = make_row(2, "2024-01-01 11:00:00", "2024-01-01 11:00:03", 3.45);

        logger.enqueue_and_flush(row1.clone());
        logger.enqueue_and_flush(row2.clone());

        // Read raw bytes
        let raw = fs::read(&path).expect("file should exist");

        // Check BOM
        assert_eq!(&raw[..3], &UTF8_BOM, "file should start with UTF-8 BOM");

        // Parse content after BOM
        let content = String::from_utf8_lossy(&raw[3..]).to_string();

        // Should contain header
        assert!(
            content.contains("회차"),
            "should contain header '회차', got: {}",
            content
        );
        assert!(
            content.contains("시작 시각"),
            "should contain header '시작 시각'"
        );
        assert!(
            content.contains("종료 시각"),
            "should contain header '종료 시각'"
        );
        assert!(
            content.contains("절단 시간(초)"),
            "should contain header '절단 시간(초)'"
        );

        // Should contain data rows with CRLF
        assert!(content.contains("1,"), "should contain first row count");
        assert!(content.contains("2,"), "should contain second row count");
        assert!(content.contains("5.12"), "should contain elapsed time");
        assert!(content.contains("3.45"), "should contain elapsed time");

        // CRLF check
        assert!(content.contains("\r\n"), "should use CRLF line endings");

        // Pending should be empty after flush
        assert_eq!(logger.pending_len(), 0);

        fs::remove_file(&path).ok();
    }

    #[test]
    fn appending_second_batch_no_duplicate_bom_or_header() {
        let path = temp_path("csv_logger_test_2.csv");
        let mut logger = CsvLogger::new(path.clone());

        // First batch
        let row1 = make_row(1, "2024-01-01 10:00:00", "2024-01-01 10:00:05", 5.0);
        logger.enqueue_and_flush(row1);

        // Second batch
        let row2 = make_row(2, "2024-01-01 11:00:00", "2024-01-01 11:00:03", 3.0);
        logger.enqueue_and_flush(row2);

        let raw = fs::read(&path).expect("file should exist");

        // BOM should appear only once at the start
        assert_eq!(&raw[..3], &UTF8_BOM);
        let content = String::from_utf8_lossy(&raw[3..]).to_string();

        // Count occurrences of "회차" — should be exactly 1
        let header_count = content.matches("회차").count();
        assert_eq!(header_count, 1, "header should appear exactly once");

        // Both rows present
        assert!(content.contains("1,"));
        assert!(content.contains("2,"));

        fs::remove_file(&path).ok();
    }

    #[test]
    fn load_last_cut_count_returns_max_and_handles_missing() {
        let path = temp_path("csv_logger_test_3.csv");

        // Missing file returns 0
        assert_eq!(load_last_cut_count(&path), 0);

        // Write some rows
        let mut logger = CsvLogger::new(path.clone());
        logger.enqueue_and_flush(make_row(5, "a", "b", 1.0));
        logger.enqueue_and_flush(make_row(12, "c", "d", 2.0));
        logger.enqueue_and_flush(make_row(3, "e", "f", 3.0));

        let max = load_last_cut_count(&path);
        assert_eq!(max, 12, "should return maximum count across rows");

        fs::remove_file(&path).ok();
    }

    #[test]
    fn backup_log_path_transforms_correctly() {
        let original = PathBuf::from("cutting_log.csv");
        let backup = backup_log_path(&original);
        assert_eq!(
            backup,
            PathBuf::from("cutting_log_backup.csv"),
            "backup path should replace .csv with _backup.csv"
        );

        // With directory
        let original2 = PathBuf::from("/some/dir/cutting_log.csv");
        let backup2 = backup_log_path(&original2);
        assert_eq!(
            backup2,
            PathBuf::from("/some/dir/cutting_log_backup.csv")
        );
    }

    #[cfg(windows)]
    fn lock_file_exclusively(path: &Path) -> File {
        use std::os::windows::fs::OpenOptionsExt;
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .share_mode(0) // Simulates Excel's exclusive lock on Windows
            .open(path)
            .expect("failed to acquire exclusive lock")
    }

    #[test]
    fn flush_or_backup_writes_to_backup_when_main_locked() {
        let path = temp_path("csv_logger_test_4.csv");
        let bpath = backup_log_path(&path);
        let _ = fs::remove_file(&bpath);

        let mut logger = CsvLogger::new(path.clone());
        logger.enqueue_and_flush(make_row(100, "t0", "t1", 3.0));
        assert_eq!(load_last_cut_count(&path), 100);

        #[cfg(windows)]
        {
            // Lock main CSV exclusively like Excel
            let lock_guard = lock_file_exclusively(&path);

            let warn = logger.enqueue_and_flush(make_row(101, "t2", "t3", 3.1));
            assert!(
                warn.as_deref().is_some_and(|m| m.contains("잠금")),
                "expected lock warning, got: {:?}",
                warn
            );
            assert_eq!(logger.pending_len(), 1);

            // Exit while still locked -> must spill row 101 to _backup.csv
            logger.flush_or_backup();
            assert_eq!(logger.pending_len(), 0);
            assert!(bpath.exists(), "backup file must be created when main is locked");
            assert_eq!(load_last_cut_count(&bpath), 101);

            // Next startup even while locked must see count=101 (never reuse 101!)
            assert_eq!(load_last_cut_count_with_backup(&path), 101);

            // Once Excel closes (drop lock), recover_backup merges 101 into main CSV and deletes backup
            drop(lock_guard);
            let mut next_logger = CsvLogger::new(path.clone());
            let merge_msg = next_logger.recover_backup();
            assert!(
                merge_msg.as_deref().is_some_and(|m| m.contains("병합 완료")),
                "expected merge message, got: {:?}",
                merge_msg
            );
            assert!(!bpath.exists(), "backup file should be removed after merge");
            assert_eq!(load_last_cut_count(&path), 101);
        }

        #[cfg(not(windows))]
        {
            // Fallback non-Windows check: make path a directory so open fails
            let _ = fs::remove_file(&path);
            fs::create_dir_all(&path).unwrap();
            let warn = logger.enqueue_and_flush(make_row(101, "t2", "t3", 3.1));
            assert!(warn.is_some());
            logger.flush_or_backup();
            assert!(bpath.exists());
            let _ = fs::remove_dir_all(&path);
        }

        fs::remove_file(&path).ok();
        fs::remove_file(&bpath).ok();
    }

    #[test]
    fn flush_returns_none_when_empty() {
        let path = temp_path("csv_logger_test_5.csv");
        let bpath = backup_log_path(&path);
        let _ = fs::remove_file(&bpath);
        let mut logger = CsvLogger::new(path.clone());
        assert!(logger.flush().is_none());
        fs::remove_file(&path).ok();
    }

    #[test]
    fn lock_warned_recovery_message() {
        let path = temp_path("csv_logger_test_6.csv");
        let bpath = backup_log_path(&path);
        let _ = fs::remove_file(&bpath);
        let mut logger = CsvLogger::new(path.clone());

        // Write a row successfully
        let msg = logger.enqueue_and_flush(make_row(1, "a", "b", 1.0));
        assert!(msg.is_none(), "first flush should succeed silently");

        #[cfg(windows)]
        {
            let lock_guard = lock_file_exclusively(&path);

            // First locked write warns once
            let warn1 = logger.enqueue_and_flush(make_row(2, "c", "d", 2.0));
            assert!(warn1.as_deref().is_some_and(|m| m.contains("임시 대기 중")));
            // Second locked write suppresses duplicate warning
            let warn2 = logger.enqueue_and_flush(make_row(3, "e", "f", 3.0));
            assert!(warn2.is_none(), "duplicate lock warning must be suppressed");
            assert_eq!(logger.pending_len(), 2);

            // Release lock -> flush writes queued rows and emits recovery message
            drop(lock_guard);
            let recovered = logger.flush();
            assert!(
                recovered
                    .as_deref()
                    .is_some_and(|m| m.contains("2건 저장 완료")),
                "expected recovery message, got: {:?}",
                recovered
            );
            assert_eq!(logger.pending_len(), 0);
            assert_eq!(load_last_cut_count(&path), 3);
        }

        fs::remove_file(&path).ok();
        fs::remove_file(&bpath).ok();
    }
}
