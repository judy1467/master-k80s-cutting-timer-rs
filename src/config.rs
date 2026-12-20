use std::fs;
use std::path::{Path, PathBuf};

use crate::protocol;
use crate::timer::{TriggerConfig, TriggerEdge};

pub fn default_config_path() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            return dir.join("cutting_timer.ini");
        }
    }
    PathBuf::from("cutting_timer.ini")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppConfig {
    pub host: String,
    pub port: u16,
    pub stations: Vec<u8>,
    pub poll_ms: u64,
    pub trigger: TriggerConfig,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            host: protocol::DEFAULT_HOST.to_string(),
            port: protocol::DEFAULT_PORT,
            stations: vec![protocol::DEFAULT_STATION],
            poll_ms: protocol::DEFAULT_POLL_MS,
            trigger: TriggerConfig::default(),
        }
    }
}

impl AppConfig {
    pub fn load(path: &Path) -> Self {
        match fs::read_to_string(path) {
            Ok(text) => Self::from_ini_str(&text),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        fs::write(path, self.to_ini_string())
    }

    pub fn to_ini_string(&self) -> String {
        let start_bit = protocol::ALL_BITS
            .get(self.trigger.start_bit_idx)
            .copied()
            .unwrap_or("P040");
        let end_bit = protocol::ALL_BITS
            .get(self.trigger.end_bit_idx)
            .copied()
            .unwrap_or("P040");

        let station_spec = protocol::format_stations(&self.stations);
        format!(
            "# MASTER-K80S 절단 시간 측정기 설정 파일\r\n\
             host = {}\r\n\
             port = {}\r\n\
             station = {}\r\n\
             poll_ms = {}\r\n\
             auto_enabled = {}\r\n\
             start_bit = {}\r\n\
             start_edge = {}\r\n\
             end_bit = {}\r\n\
             end_edge = {}\r\n",
            self.host.trim(),
            self.port,
            station_spec,
            self.poll_ms,
            self.trigger.auto_enabled,
            start_bit,
            self.trigger.start_edge.as_config_str(),
            end_bit,
            self.trigger.end_edge.as_config_str(),
        )
    }

    pub fn from_ini_str(raw: &str) -> Self {
        let mut cfg = Self::default();
        let text = raw.strip_prefix('\u{feff}').unwrap_or(raw);

        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
                continue;
            }
            let Some((key, val)) = trimmed.split_once('=') else {
                continue;
            };
            let key = key.trim().to_ascii_lowercase();
            let val = val.trim();

            match key.as_str() {
                "host" => {
                    if !val.is_empty() {
                        cfg.host = val.to_string();
                    }
                }
                "port" => {
                    if let Ok(v) = val.parse::<u16>() {
                        if v >= 1 {
                            cfg.port = v;
                        }
                    }
                }
                "station" | "stations" => {
                    if let Ok(list) = protocol::parse_stations(val) {
                        cfg.stations = list;
                    }
                }
                "poll_ms" => {
                    if let Ok(v) = val.parse::<u64>() {
                        if (30..=10000).contains(&v) {
                            cfg.poll_ms = v;
                        }
                    }
                }
                "auto_enabled" => match val.to_ascii_lowercase().as_str() {
                    "true" | "1" | "yes" => cfg.trigger.auto_enabled = true,
                    "false" | "0" | "no" => cfg.trigger.auto_enabled = false,
                    _ => {}
                },
                "start_bit" => {
                    if let Some(idx) = protocol::bit_index(val) {
                        cfg.trigger.start_bit_idx = idx;
                    }
                }
                "start_edge" => {
                    if let Some(edge) = TriggerEdge::from_config_str(val) {
                        cfg.trigger.start_edge = edge;
                    }
                }
                "end_bit" => {
                    if let Some(idx) = protocol::bit_index(val) {
                        cfg.trigger.end_bit_idx = idx;
                    }
                }
                "end_edge" => {
                    if let Some(edge) = TriggerEdge::from_config_str(val) {
                        cfg.trigger.end_edge = edge;
                    }
                }
                _ => {}
            }
        }

        cfg
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_ini_serialization() {
        let cfg = AppConfig {
            host: "192.168.0.55".to_string(),
            port: 9001,
            stations: vec![0, 1, 2, 5],
            poll_ms: 150,
            trigger: TriggerConfig {
                auto_enabled: false,
                start_bit_idx: 3,  // P003
                start_edge: TriggerEdge::OnRising,
                end_bit_idx: 34,   // P042
                end_edge: TriggerEdge::OnFalling,
            },
        };

        let text = cfg.to_ini_string();
        assert!(text.contains("station = 0-2,5"));
        assert!(text.contains("start_bit = P003"));
        assert!(text.contains("end_bit = P042"));

        let parsed = AppConfig::from_ini_str(&text);
        assert_eq!(parsed, cfg);
    }

    #[test]
    fn invalid_values_fallback_gracefully_to_defaults() {
        let corrupt = "\u{feff}# comment\r\n\
            host = \r\n\
            port = 99999\r\n\
            station = 99\r\n\
            poll_ms = 5\r\n\
            start_bit = INVALID\r\n\
            end_edge = ???\r\n\
            end_bit = p01a\r\n";

        let parsed = AppConfig::from_ini_str(corrupt);
        let def = AppConfig::default();
        assert_eq!(parsed.host, def.host);
        assert_eq!(parsed.port, def.port);
        assert_eq!(parsed.stations, def.stations);
        assert_eq!(parsed.poll_ms, def.poll_ms);
        assert_eq!(parsed.trigger.start_bit_idx, def.trigger.start_bit_idx);
        assert_eq!(parsed.trigger.end_edge, def.trigger.end_edge);
        // Valid lowercase bit should still parse cleanly
        assert_eq!(parsed.trigger.end_bit_idx, protocol::bit_index("P01A").unwrap());
    }
}
