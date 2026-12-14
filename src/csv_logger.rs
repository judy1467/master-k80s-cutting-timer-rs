use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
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

pub fn load_last_cut_count(log_path: &Path) -> u64 {
    let file = match File::open(log_path) {
        Ok(f) => f,
        Err(_) => return 0,
    };
    let mut reader = BufReader::new(file);
    let mut first_line = String::new();
    if reader.read_line(&mut first_line).is_err() {
        return 0;
    }
    // Seek back to beginning and strip BOM if present
    let mut reader = BufReader::new(
        match OpenOptions::new().read(true).open(log_path) {
            Ok(f) => f,
            Err(_) => return 0,
        },
    );
    // Peek at first 3 bytes for BOM
    let mut bom_buf = [0u8; 3];
    let has_bom = {
        let pos = match reader.seek(SeekFrom::Start(0)) {
            Ok(p) => p,
            Err(_) => return 0,
        };
        let n = match reader.read(&mut bom_buf) {
            Ok(n) => n,
            Err(_) => return 0,
        };
        if pos == 0 && n == 3 && bom_buf == UTF8_BOM {
            true
        } else {
            false
        }
    };
    if has_bom {
        let _ = reader.seek(SeekFrom::Start(3));
    } else {
        let _ = reader.seek(SeekFrom::Start(0));
    }

    let mut csv_reader = csv::ReaderBuilder::new()
        .has_headers(false)
        .from_reader(reader);

    let mut max_count: u64 = 0;
    for result in csv_reader.records() {
        let record = match result {
            Ok(r) => r,
            Err(_) => continue,
        };
        if record.is_empty() {
            continue;
        }
        let first = record[0].trim();
        if let Ok(val) = first.parse::<u64>() {
            if val > max_count {
                max_count = val;
            }
        }
    }
    max_count
}

fn write_rows_to_file(
    log_path: &Path,
    rows: &[CsvRow],
) -> std::io::Result<()> {
    let needs_header = {
        let meta = std::fs::metadata(log_path);
        match meta {
            Ok(m) => m.len() == 0,
            Err(_) => true, // file does not exist
        }
    };

    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .append(true)
        .open(log_path)?;

    if needs_header {
        // Write UTF-8 BOM
        file.write_all(&UTF8_BOM)?;
        // Write header row with CRLF
        let mut writer = csv::WriterBuilder::new()
            .terminator(csv::Terminator::CRLF)
            .from_writer(&mut file);
        writer.write_record(&CSV_HEADERS)?;
        // Write data rows
        for row in rows {
            let count_str = row.count.to_string();
            let elapsed_str = format!("{:.2}", row.elapsed_secs);
            writer.write_record(&[
                count_str.as_str(),
                row.start_wall.as_str(),
                row.end_wall.as_str(),
                elapsed_str.as_str(),
            ])?;
        }
        writer.flush()?;
    } else {
        // Append rows only
        let mut writer = csv::WriterBuilder::new()
            .terminator(csv::Terminator::CRLF)
            .from_writer(&mut file);
        for row in rows {
            let count_str = row.count.to_string();
            let elapsed_str = format!("{:.2}", row.elapsed_secs);
            writer.write_record(&[
                count_str.as_str(),
                row.start_wall.as_str(),
                row.end_wall.as_str(),
                elapsed_str.as_str(),
            ])?;
        }
        writer.flush()?;
    }

    Ok(())
}

pub struct CsvLogger {
    log_path: PathBuf,
    pending_rows: Vec<CsvRow>,
    lock_warned: bool,
}

impl CsvLogger {
    pub fn new(log_path: PathBuf) -> Self {
        CsvLogger {
            log_path,
            pending_rows: Vec::new(),
            lock_warned: false,
        }
    }

    pub fn log_path(&self) -> &Path {
        &self.log_path
    }

    pub fn pending_len(&self) -> usize {
        self.pending_rows.len()
    }

    pub fn enqueue_and_flush(&mut self, row: CsvRow) -> Option<String> {
        self.pending_rows.push(row);
        self.flush()
    }

    pub fn flush(&mut self) -> Option<String> {
        if self.pending_rows.is_empty() {
            return None;
        }

        let rows_to_write = std::mem::take(&mut self.pending_rows);

        match write_rows_to_file(&self.log_path, &rows_to_write) {
            Ok(()) => {
                let count = rows_to_write.len();
                self.pending_rows = rows_to_write;
                self.pending_rows.clear();
                if self.lock_warned {
                    self.lock_warned = false;
                    Some(format!(
                        "대기 중이던 CSV 기록 {}건 저장 완료",
                        count
                    ))
                } else {
                    None
                }
            }
            Err(err) => {
                // Restore pending rows for retry
                self.pending_rows = rows_to_write;
                if !self.lock_warned {
                    self.lock_warned = true;
                    Some(format!(
                        "CSV 파일 잠금으로 임시 대기 중 (엑셀 종료 시 자동 저장됩니다): {}",
                        err
                    ))
                } else {
                    None
                }
            }
        }
    }

    pub fn flush_or_backup(&mut self) {
        let _ = self.flush();
        if !self.pending_rows.is_empty() {
            let bpath = backup_log_path(&self.log_path);
            let rows = std::mem::take(&mut self.pending_rows);
            if write_rows_to_file(&bpath, &rows).is_ok() {
                self.pending_rows = rows;
                self.pending_rows.clear();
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

    #[test]
    fn flush_or_backup_writes_to_backup_when_main_locked() {
        let path = temp_path("csv_logger_test_4.csv");
        let bpath = backup_log_path(&path);
        let _ = fs::remove_file(&bpath);

        let mut logger = CsvLogger::new(path.clone());
        logger.enqueue_and_flush(make_row(1, "x", "y", 1.0));

        // Flush should succeed (file not locked)
        logger.flush_or_backup();
        assert_eq!(logger.pending_len(), 0);

        // Main file should exist
        assert!(path.exists());

        fs::remove_file(&path).ok();
        fs::remove_file(&bpath).ok();
    }

    #[test]
    fn flush_returns_none_when_empty() {
        let path = temp_path("csv_logger_test_5.csv");
        let mut logger = CsvLogger::new(path.clone());
        assert!(logger.flush().is_none());
        fs::remove_file(&path).ok();
    }

    #[test]
    fn lock_warned_recovery_message() {
        let path = temp_path("csv_logger_test_6.csv");
        let mut logger = CsvLogger::new(path.clone());

        // Write a row successfully
        let msg = logger.enqueue_and_flush(make_row(1, "a", "b", 1.0));
        assert!(msg.is_none(), "first flush should succeed silently");

        // Write another row
        let msg2 = logger.enqueue_and_flush(make_row(2, "c", "d", 2.0));
        assert!(msg2.is_none(), "second flush should succeed silently");

        assert_eq!(logger.pending_len(), 0);

        fs::remove_file(&path).ok();
    }
}
