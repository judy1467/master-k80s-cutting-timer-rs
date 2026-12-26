use std::collections::{BTreeMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub const CSV_HEADERS: [&str; 5] = ["국번", "회차", "시작 시각", "종료 시각", "절단 시간(초)"];
pub const UTF8_BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];

#[derive(Debug, Clone, PartialEq)]
pub struct CsvRow {
    pub station: u8,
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

pub fn load_last_cut_counts(log_path: &Path) -> BTreeMap<u8, u64> {
    let mut counts: BTreeMap<u8, u64> = BTreeMap::new();
    let Ok(rows) = read_data_rows(log_path) else {
        return counts;
    };
    for row in rows {
        let entry = counts.entry(row.station).or_insert(0);
        if row.count > *entry {
            *entry = row.count;
        }
    }
    counts
}

/// Return the highest `count` per station across both the primary CSV log and
/// any unmerged `_backup.csv` left behind by a previous locked shutdown.
pub fn load_last_cut_counts_with_backup(log_path: &Path) -> BTreeMap<u8, u64> {
    let mut counts = load_last_cut_counts(log_path);
    for (st, c) in load_last_cut_counts(&backup_log_path(log_path)) {
        let entry = counts.entry(st).or_insert(0);
        if c > *entry {
            *entry = c;
        }
    }
    counts
}

/// Return the most recent row (highest `count`) per station from the log + backup.
pub fn load_last_rows_with_backup(log_path: &Path) -> BTreeMap<u8, CsvRow> {
    let mut last: BTreeMap<u8, CsvRow> = BTreeMap::new();
    for path in [log_path.to_path_buf(), backup_log_path(log_path)] {
        let Ok(rows) = read_data_rows(&path) else {
            continue;
        };
        for row in rows {
            match last.get(&row.station) {
                Some(existing) if existing.count >= row.count => {}
                _ => {
                    last.insert(row.station, row);
                }
            }
        }
    }
    last
}

fn parse_wall_timestamp(raw: &str) -> Option<chrono::NaiveDateTime> {
    let s = raw.trim();
    chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S")
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M"))
        .ok()
}

/// Return the chronologically latest row per station across the primary CSV log
/// and any unmerged `_backup.csv`. When both rows have parseable timestamps,
/// compares real `NaiveDateTime` values (with later file order winning on ties);
/// if Excel reformatted a timestamp into a non-standard string, falls back to
/// append-only file order so startup restores the active batch's count and last
/// cut time rather than an older batch's higher count.
pub fn load_latest_rows_with_backup(log_path: &Path) -> BTreeMap<u8, CsvRow> {
    let mut latest: BTreeMap<u8, CsvRow> = BTreeMap::new();
    for path in [log_path.to_path_buf(), backup_log_path(log_path)] {
        let Ok(rows) = read_data_rows(&path) else {
            continue;
        };
        for row in rows {
            let keep_existing = match latest.get(&row.station) {
                Some(existing) => match (
                    parse_wall_timestamp(&existing.end_wall),
                    parse_wall_timestamp(&row.end_wall),
                ) {
                    (Some(ex_dt), Some(new_dt)) => ex_dt > new_dt,
                    // Unparseable (e.g., Excel-reformatted) timestamps fall back to file order.
                    _ => false,
                },
                None => false,
            };
            if !keep_existing {
                latest.insert(row.station, row);
            }
        }
    }
    latest
}

pub fn load_last_cut_count_for_station_with_backup(log_path: &Path, station: u8) -> u64 {
    load_last_cut_counts_with_backup(log_path)
        .get(&station)
        .copied()
        .unwrap_or(0)
}

pub fn load_last_cut_count(log_path: &Path) -> u64 {
    load_last_cut_counts(log_path)
        .values()
        .copied()
        .max()
        .unwrap_or(0)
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
        if record.len() >= 5 {
            let Ok(station) = record[0].trim().parse::<u8>() else {
                continue; // skip header row ("국번")
            };
            if station > 31 {
                continue;
            }
            let Ok(count) = record[1].trim().parse::<u64>() else {
                continue;
            };
            let elapsed_secs = record[4].trim().parse::<f64>().unwrap_or(0.0);
            rows.push(CsvRow {
                station,
                count,
                start_wall: record[2].to_string(),
                end_wall: record[3].to_string(),
                elapsed_secs,
            });
        } else if record.len() == 4 {
            // Legacy 4-column format: 회차, 시작 시각, 종료 시각, 절단 시간(초)
            let Ok(count) = record[0].trim().parse::<u64>() else {
                continue; // skip header row ("회차")
            };
            let elapsed_secs = record[3].trim().parse::<f64>().unwrap_or(0.0);
            rows.push(CsvRow {
                station: 0,
                count,
                start_wall: record[1].to_string(),
                end_wall: record[2].to_string(),
                elapsed_secs,
            });
        }
    }

    Ok(rows)
}

fn has_legacy_4col_header(log_path: &Path) -> bool {
    let Ok(mut reader) = open_csv_reader(log_path) else {
        return false;
    };
    if let Some(Ok(first)) = reader.records().next() {
        return first.len() == 4 && first.get(0).map(|s| s.trim()) == Some("회차");
    }
    false
}

fn is_bom_only_file(log_path: &Path) -> bool {
    let Ok(bytes) = std::fs::read(log_path) else {
        return false;
    };
    bytes.as_slice() == UTF8_BOM
}

fn write_rows_to_file(log_path: &Path, rows: &[CsvRow]) -> std::io::Result<()> {
    let file_len = std::fs::metadata(log_path).map(|m| m.len()).unwrap_or(0);
    let file_exists_nonempty = file_len > 0;

    if file_exists_nonempty && has_legacy_4col_header(log_path) {
        // Probe writability first so Excel exclusive locks fail fast without leaving a temp file.
        let probe = OpenOptions::new().write(true).open(log_path)?;
        drop(probe);

        // Upgrade legacy 4-column CSV atomically via sibling temp file + sync_all + rename.
        let existing_rows = read_data_rows(log_path)?;
        let mut tmp_os = log_path.as_os_str().to_os_string();
        tmp_os.push(".tmp");
        let tmp_path = PathBuf::from(tmp_os);

        let mut tmp_file = File::create(&tmp_path)?;
        let write_res = (|| -> std::io::Result<()> {
            tmp_file.write_all(&UTF8_BOM)?;
            let mut writer = csv::WriterBuilder::new()
                .terminator(csv::Terminator::CRLF)
                .from_writer(&mut tmp_file);
            writer.write_record(CSV_HEADERS)?;

            for row in existing_rows.iter().chain(rows.iter()) {
                let station_str = row.station.to_string();
                let count_str = row.count.to_string();
                let elapsed_str = format!("{:.2}", row.elapsed_secs);
                writer.write_record([
                    station_str.as_str(),
                    count_str.as_str(),
                    row.start_wall.as_str(),
                    row.end_wall.as_str(),
                    elapsed_str.as_str(),
                ])?;
            }
            writer.flush()?;
            drop(writer);
            tmp_file.sync_all()?;
            Ok(())
        })();
        drop(tmp_file);

        if let Err(err) = write_res {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err);
        }
        if let Err(err) = std::fs::rename(&tmp_path, log_path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err);
        }
        return Ok(());
    }

    let bom_only = file_len == 3 && is_bom_only_file(log_path);
    let needs_bom = !file_exists_nonempty;
    let needs_header = !file_exists_nonempty || bom_only;

    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)?;

    if needs_bom {
        file.write_all(&UTF8_BOM)?;
    }

    let mut writer = csv::WriterBuilder::new()
        .terminator(csv::Terminator::CRLF)
        .from_writer(&mut file);

    if needs_header {
        writer.write_record(CSV_HEADERS)?;
    }

    for row in rows {
        let station_str = row.station.to_string();
        let count_str = row.count.to_string();
        let elapsed_str = format!("{:.2}", row.elapsed_secs);
        writer.write_record([
            station_str.as_str(),
            count_str.as_str(),
            row.start_wall.as_str(),
            row.end_wall.as_str(),
            elapsed_str.as_str(),
        ])?;
    }
    writer.flush()?;
    drop(writer);
    file.sync_all()?;

    Ok(())
}

pub struct CsvLogger {
    log_path: PathBuf,
    pending_rows: Vec<CsvRow>,
    backed_up_count: usize,
    lock_warned: bool,
    backup_pending: bool,
}

impl CsvLogger {
    pub fn new(log_path: PathBuf) -> Self {
        let backup_pending = backup_log_path(&log_path).exists();
        CsvLogger {
            log_path,
            pending_rows: Vec::new(),
            backed_up_count: 0,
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
        let existing_keys: HashSet<(u8, u64, String, String, String)> = read_data_rows(&self.log_path)
            .unwrap_or_default()
            .into_iter()
            .map(|r| {
                (
                    r.station,
                    r.count,
                    r.start_wall,
                    r.end_wall,
                    format!("{:.2}", r.elapsed_secs),
                )
            })
            .collect();

        let rows_to_merge: Vec<CsvRow> = backup_rows
            .into_iter()
            .filter(|r| {
                !existing_keys.contains(&(
                    r.station,
                    r.count,
                    r.start_wall.clone(),
                    r.end_wall.clone(),
                    format!("{:.2}", r.elapsed_secs),
                ))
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

    fn mirror_unbacked_to_backup(&mut self) {
        if self.backed_up_count >= self.pending_rows.len() {
            return;
        }
        let bpath = backup_log_path(&self.log_path);
        let suffix = &self.pending_rows[self.backed_up_count..];
        if write_rows_to_file(&bpath, suffix).is_ok() {
            self.backed_up_count = self.pending_rows.len();
            self.backup_pending = true;
        }
    }

    pub fn flush(&mut self) -> Option<String> {
        let mut status_msgs: Vec<String> = Vec::new();

        // If a pre-existing backup from an earlier run is still waiting and we have
        // not yet mirrored current pending_rows, attempt recovery first.
        if self.backup_pending && self.backed_up_count == 0 {
            if let Some(msg) = self.recover_backup() {
                status_msgs.push(msg);
            }
            if self.backup_pending {
                if !self.pending_rows.is_empty() {
                    self.mirror_unbacked_to_backup();
                }
                return if status_msgs.is_empty() {
                    None
                } else {
                    Some(status_msgs.join(" / "))
                };
            }
        }

        if self.pending_rows.is_empty() {
            if self.backup_pending {
                if let Some(msg) = self.recover_backup() {
                    status_msgs.push(msg);
                }
            }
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
                self.backed_up_count = 0;
                if self.lock_warned {
                    self.lock_warned = false;
                    status_msgs.push(format!("대기 중이던 CSV 기록 {}건 저장 완료", count));
                }
                if self.backup_pending {
                    if let Some(msg) = self.recover_backup() {
                        status_msgs.push(msg);
                    }
                }
            }
            Err(err) => {
                // Restore pending rows for retry and immediately mirror unsaved rows to _backup.csv
                // so a sudden power cut while Excel holds the main CSV never loses data.
                self.pending_rows = rows_to_write;
                self.mirror_unbacked_to_backup();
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
            self.mirror_unbacked_to_backup();
            if self.backed_up_count >= self.pending_rows.len() {
                self.pending_rows.clear();
                self.backed_up_count = 0;
                self.backup_pending = true;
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

    fn make_row(station: u8, count: u64, start: &str, end: &str, secs: f64) -> CsvRow {
        CsvRow {
            station,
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

        let row1 = make_row(0, 1, "2024-01-01 10:00:00", "2024-01-01 10:00:05", 5.12);
        let row2 = make_row(2, 2, "2024-01-01 11:00:00", "2024-01-01 11:00:03", 3.45);

        logger.enqueue_and_flush(row1.clone());
        logger.enqueue_and_flush(row2.clone());

        // Read raw bytes
        let raw = fs::read(&path).expect("file should exist");

        // Check BOM
        assert_eq!(&raw[..3], &UTF8_BOM, "file should start with UTF-8 BOM");

        // Parse content after BOM
        let content = String::from_utf8_lossy(&raw[3..]).to_string();

        // Should contain 5-column header
        assert!(content.contains("국번"), "should contain header '국번'");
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
        assert!(content.contains("0,1,"), "should contain first row station+count");
        assert!(content.contains("2,2,"), "should contain second row station+count");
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
        let row1 = make_row(0, 1, "2024-01-01 10:00:00", "2024-01-01 10:00:05", 5.0);
        logger.enqueue_and_flush(row1);

        // Second batch
        let row2 = make_row(1, 2, "2024-01-01 11:00:00", "2024-01-01 11:00:03", 3.0);
        logger.enqueue_and_flush(row2);

        let raw = fs::read(&path).expect("file should exist");

        // BOM should appear only once at the start
        assert_eq!(&raw[..3], &UTF8_BOM);
        let content = String::from_utf8_lossy(&raw[3..]).to_string();

        // Count occurrences of "회차" — should be exactly 1
        let header_count = content.matches("회차").count();
        assert_eq!(header_count, 1, "header should appear exactly once");

        // Both rows present
        assert!(content.contains("0,1,"));
        assert!(content.contains("1,2,"));

        fs::remove_file(&path).ok();
    }

    #[test]
    fn load_last_cut_count_returns_max_and_handles_missing() {
        let path = temp_path("csv_logger_test_3.csv");

        // Missing file returns 0
        assert_eq!(load_last_cut_count(&path), 0);

        // Write some rows
        let mut logger = CsvLogger::new(path.clone());
        logger.enqueue_and_flush(make_row(0, 5, "a", "b", 1.0));
        logger.enqueue_and_flush(make_row(1, 12, "c", "d", 2.0));
        logger.enqueue_and_flush(make_row(0, 3, "e", "f", 3.0));

        let max = load_last_cut_count(&path);
        assert_eq!(max, 12, "should return maximum count across rows");
        let per_st = load_last_cut_counts(&path);
        assert_eq!(per_st.get(&0).copied(), Some(5));
        assert_eq!(per_st.get(&1).copied(), Some(12));

        fs::remove_file(&path).ok();
    }

    #[test]
    fn per_station_counts_with_backup_merge() {
        let path = temp_path("csv_logger_test_per_st.csv");
        let bpath = backup_log_path(&path);
        let _ = fs::remove_file(&bpath);

        write_rows_to_file(
            &path,
            &[
                make_row(0, 10, "t0", "t1", 3.0),
                make_row(1, 4, "t0", "t1", 2.5),
                make_row(2, 7, "t0", "t1", 4.0),
            ],
        )
        .unwrap();
        write_rows_to_file(
            &bpath,
            &[
                make_row(0, 11, "t2", "t3", 3.1),
                make_row(2, 6, "t2", "t3", 3.9),
            ],
        )
        .unwrap();

        let counts = load_last_cut_counts_with_backup(&path);
        assert_eq!(counts.get(&0).copied(), Some(11));
        assert_eq!(counts.get(&1).copied(), Some(4));
        assert_eq!(counts.get(&2).copied(), Some(7));
        assert_eq!(load_last_cut_count_for_station_with_backup(&path, 1), 4);
        assert_eq!(load_last_cut_count_for_station_with_backup(&path, 9), 0);

        fs::remove_file(&path).ok();
        fs::remove_file(&bpath).ok();
    }

    #[test]
    fn legacy_4col_csv_upgrades_automatically_on_append() {
        let path = temp_path("csv_logger_test_legacy.csv");
        let mut legacy_bytes = Vec::new();
        legacy_bytes.extend_from_slice(&UTF8_BOM);
        legacy_bytes.extend_from_slice(
            "회차,시작 시각,종료 시각,절단 시간(초)\r\n1,2024-01-01 09:00:00,2024-01-01 09:00:03,3.20\r\n"
                .as_bytes(),
        );
        fs::write(&path, legacy_bytes).unwrap();

        assert_eq!(load_last_cut_count_for_station_with_backup(&path, 0), 1);

        let mut logger = CsvLogger::new(path.clone());
        logger.enqueue_and_flush(make_row(2, 1, "2024-01-01 09:01:00", "2024-01-01 09:01:04", 4.10));

        let rows = read_data_rows(&path).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].station, 0);
        assert_eq!(rows[0].count, 1);
        assert_eq!(rows[1].station, 2);
        assert_eq!(rows[1].count, 1);

        let content = String::from_utf8_lossy(&fs::read(&path).unwrap()[3..]).to_string();
        assert!(content.starts_with("국번,회차,시작 시각,종료 시각,절단 시간(초)\r\n"));

        fs::remove_file(&path).ok();
    }

    #[test]
    fn backup_dedup_keeps_different_stations_same_count_and_timestamp() {
        let path = temp_path("csv_logger_test_dedup_station.csv");
        let bpath = backup_log_path(&path);
        let _ = fs::remove_file(&bpath);

        write_rows_to_file(
            &path,
            &[make_row(0, 1, "2024-01-01 10:00:00", "2024-01-01 10:00:03", 3.0)],
        )
        .unwrap();
        write_rows_to_file(
            &bpath,
            &[
                make_row(0, 1, "2024-01-01 10:00:00", "2024-01-01 10:00:03", 3.0), // duplicate
                make_row(1, 1, "2024-01-01 10:00:00", "2024-01-01 10:00:03", 3.0), // different station!
            ],
        )
        .unwrap();

        let mut logger = CsvLogger::new(path.clone());
        let msg = logger.recover_backup();
        assert!(msg.as_deref().is_some_and(|m| m.contains("1건")));

        let rows = read_data_rows(&path).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].station, 0);
        assert_eq!(rows[1].station, 1);

        fs::remove_file(&path).ok();
        fs::remove_file(&bpath).ok();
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
        logger.enqueue_and_flush(make_row(0, 100, "t0", "t1", 3.0));
        assert_eq!(load_last_cut_count(&path), 100);

        #[cfg(windows)]
        {
            // Lock main CSV exclusively like Excel
            let lock_guard = lock_file_exclusively(&path);

            let warn = logger.enqueue_and_flush(make_row(0, 101, "t2", "t3", 3.1));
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
            let warn = logger.enqueue_and_flush(make_row(0, 101, "t2", "t3", 3.1));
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
        let msg = logger.enqueue_and_flush(make_row(0, 1, "a", "b", 1.0));
        assert!(msg.is_none(), "first flush should succeed silently");

        #[cfg(windows)]
        {
            let lock_guard = lock_file_exclusively(&path);

            // First locked write warns once
            let warn1 = logger.enqueue_and_flush(make_row(0, 2, "c", "d", 2.0));
            assert!(warn1.as_deref().is_some_and(|m| m.contains("임시 대기 중")));
            // Second locked write suppresses duplicate warning
            let warn2 = logger.enqueue_and_flush(make_row(0, 3, "e", "f", 3.0));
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

    #[test]
    fn live_incremental_backup_persists_before_shutdown_and_cleans_up() {
        let path = temp_path("csv_logger_test_live_backup.csv");
        let bpath = backup_log_path(&path);
        let _ = fs::remove_file(&bpath);
        let mut logger = CsvLogger::new(path.clone());

        logger.enqueue_and_flush(make_row(0, 1, "a", "b", 1.0));

        #[cfg(windows)]
        {
            let lock_guard = lock_file_exclusively(&path);

            let _ = logger.enqueue_and_flush(make_row(0, 2, "c", "d", 2.0));
            let _ = logger.enqueue_and_flush(make_row(0, 3, "e", "f", 3.0));
            // Mirrored to _backup.csv immediately (even before flush_or_backup on exit!)
            assert!(bpath.exists());
            assert_eq!(load_last_cut_count(&bpath), 3);
            assert_eq!(read_data_rows(&bpath).unwrap().len(), 2);
            assert_eq!(logger.pending_len(), 2);

            // Unlock and flush in the same session -> writes 2 rows once and removes _backup.csv
            drop(lock_guard);
            let msg = logger.flush();
            assert!(msg.as_deref().is_some_and(|m| m.contains("2건 저장 완료")));
            assert!(!bpath.exists());
            assert_eq!(read_data_rows(&path).unwrap().len(), 3);
        }

        fs::remove_file(&path).ok();
        fs::remove_file(&bpath).ok();
    }

    #[test]
    fn latest_rows_prefers_newer_batch_after_counter_reset() {
        let path = temp_path("csv_logger_test_latest_after_reset.csv");
        let bpath = backup_log_path(&path);
        let _ = fs::remove_file(&bpath);

        // Batch 1 reached count 10; then counter was reset and Batch 2 logged count 1..2
        write_rows_to_file(
            &path,
            &[
                make_row(0, 10, "2026-12-27 00:10:00", "2026-12-27 00:11:00", 60.0),
                make_row(0, 1, "2026-12-27 00:20:00", "2026-12-27 00:21:15", 75.0),
                make_row(1, 8, "2026-12-27 00:15:00", "2026-12-27 00:16:00", 55.0),
            ],
        )
        .unwrap();
        // Unmerged backup has Batch 2 cut #2 on station 0
        write_rows_to_file(
            &bpath,
            &[make_row(
                0,
                2,
                "2026-12-27 00:22:00",
                "2026-12-27 00:23:12",
                72.5,
            )],
        )
        .unwrap();

        let latest = load_latest_rows_with_backup(&path);
        let st0 = latest.get(&0).expect("station 0 row expected");
        assert_eq!(st0.count, 2);
        assert!((st0.elapsed_secs - 72.5).abs() < 1e-6);

        let st1 = latest.get(&1).expect("station 1 row expected");
        assert_eq!(st1.count, 8);
        assert!((st1.elapsed_secs - 55.0).abs() < 1e-6);

        fs::remove_file(&path).ok();
        fs::remove_file(&bpath).ok();
    }

    #[test]
    fn latest_rows_handles_excel_reformatted_and_out_of_order_timestamps() {
        let path = temp_path("csv_logger_test_latest_excel_ts.csv");
        let bpath = backup_log_path(&path);
        let _ = fs::remove_file(&bpath);

        // Station 0: Excel reformatted "09:05:00" as "9:05:00" before "10:00:00".
        // Lexicographical comparison would wrongly put '9' > '1', whereas NaiveDateTime
        // parses both and picks 10:00:00 (count 1 after reset).
        // Station 1: Non-ISO locale timestamp falls back cleanly to append order.
        write_rows_to_file(
            &path,
            &[
                make_row(0, 10, "2026-12-27 9:00:00", "2026-12-27 9:05:00", 60.0),
                make_row(0, 1, "2026-12-27 9:59:00", "2026-12-27 10:00:00", 65.0),
                make_row(1, 9, "2026-12-27 오전 9:00:00", "2026-12-27 오전 9:01:00", 50.0),
                make_row(1, 2, "2026-12-27 오전 10:00:00", "2026-12-27 오전 10:01:00", 70.0),
            ],
        )
        .unwrap();

        let latest = load_latest_rows_with_backup(&path);
        assert_eq!(latest.get(&0).unwrap().count, 1);
        assert_eq!(latest.get(&1).unwrap().count, 2);

        fs::remove_file(&path).ok();
        fs::remove_file(&bpath).ok();
    }
}
