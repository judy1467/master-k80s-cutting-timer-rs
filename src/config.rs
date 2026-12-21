use std::collections::BTreeMap;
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
    pub default_trigger: TriggerConfig,
    pub station_triggers: BTreeMap<u8, TriggerConfig>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            host: protocol::DEFAULT_HOST.to_string(),
            port: protocol::DEFAULT_PORT,
            stations: vec![protocol::DEFAULT_STATION],
            poll_ms: protocol::DEFAULT_POLL_MS,
            default_trigger: TriggerConfig::default(),
            station_triggers: BTreeMap::new(),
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

    pub fn trigger_for(&self, station: u8) -> TriggerConfig {
        self.station_triggers
            .get(&station)
            .cloned()
            .unwrap_or_else(|| self.default_trigger.clone())
    }

    pub fn set_trigger_for(&mut self, station: u8, trigger: TriggerConfig) {
        self.station_triggers.insert(station, trigger.clone());
        if self.stations.len() == 1 && self.stations[0] == station {
            self.default_trigger = trigger;
        }
    }

    pub fn to_ini_string(&self) -> String {
        let start_bit = protocol::ALL_BITS
            .get(self.default_trigger.start_bit_idx)
            .copied()
            .unwrap_or("P040");
        let end_bit = protocol::ALL_BITS
            .get(self.default_trigger.end_bit_idx)
            .copied()
            .unwrap_or("P040");
        let disc_bit = self.default_trigger.disc_bit_name().unwrap_or("NONE");
        let disc_active = if self.default_trigger.disc_active_on {
            "on"
        } else {
            "off"
        };

        let station_spec = protocol::format_stations(&self.stations);
        let mut out = format!(
            "# MASTER-K80S 절단 시간 측정기 설정 파일\r\n\
             host = {}\r\n\
             port = {}\r\n\
             station = {}\r\n\
             poll_ms = {}\r\n\
             auto_enabled = {}\r\n\
             start_bit = {}\r\n\
             start_edge = {}\r\n\
             end_bit = {}\r\n\
             end_edge = {}\r\n\
             disc_bit = {}\r\n\
             disc_active = {}\r\n",
            self.host.trim(),
            self.port,
            station_spec,
            self.poll_ms,
            self.default_trigger.auto_enabled,
            start_bit,
            self.default_trigger.start_edge.as_config_str(),
            end_bit,
            self.default_trigger.end_edge.as_config_str(),
            disc_bit,
            disc_active,
        );

        for (&st, trig) in &self.station_triggers {
            let st_start = protocol::ALL_BITS
                .get(trig.start_bit_idx)
                .copied()
                .unwrap_or("P040");
            let st_end = protocol::ALL_BITS
                .get(trig.end_bit_idx)
                .copied()
                .unwrap_or("P040");
            let st_disc = trig.disc_bit_name().unwrap_or("NONE");
            let st_disc_active = if trig.disc_active_on { "on" } else { "off" };
            out.push_str(&format!(
                "\r\n[station.{}]\r\n\
                 auto_enabled = {}\r\n\
                 start_bit = {}\r\n\
                 start_edge = {}\r\n\
                 end_bit = {}\r\n\
                 end_edge = {}\r\n\
                 disc_bit = {}\r\n\
                 disc_active = {}\r\n",
                st,
                trig.auto_enabled,
                st_start,
                trig.start_edge.as_config_str(),
                st_end,
                trig.end_edge.as_config_str(),
                st_disc,
                st_disc_active,
            ));
        }

        out
    }

    fn apply_trigger_kv(trig: &mut TriggerConfig, key: &str, val: &str) {
        match key {
            "auto_enabled" => match val.to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" => trig.auto_enabled = true,
                "false" | "0" | "no" => trig.auto_enabled = false,
                _ => {}
            },
            "start_bit" => {
                if let Some(idx) = protocol::bit_index(val) {
                    trig.start_bit_idx = idx;
                }
            }
            "start_edge" => {
                if let Some(edge) = TriggerEdge::from_config_str(val) {
                    trig.start_edge = edge;
                }
            }
            "end_bit" => {
                if let Some(idx) = protocol::bit_index(val) {
                    trig.end_bit_idx = idx;
                }
            }
            "end_edge" => {
                if let Some(edge) = TriggerEdge::from_config_str(val) {
                    trig.end_edge = edge;
                }
            }
            "disc_bit" => {
                let lower = val.trim().to_ascii_lowercase();
                if lower.is_empty() || matches!(lower.as_str(), "none" | "off" | "미사용") {
                    trig.disc_bit_idx = None;
                } else if let Some(idx) = protocol::bit_index(val) {
                    trig.disc_bit_idx = Some(idx);
                }
            }
            "disc_active" => match val.trim().to_ascii_lowercase().as_str() {
                "on" | "high" | "true" | "1" | "rising" => trig.disc_active_on = true,
                "off" | "low" | "false" | "0" | "falling" => trig.disc_active_on = false,
                _ => {}
            },
            _ => {}
        }
    }

    pub fn from_ini_str(raw: &str) -> Self {
        let mut cfg = Self::default();
        let text = raw.strip_prefix('\u{feff}').unwrap_or(raw);
        let mut current_station: Option<u8> = None;

        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
                continue;
            }
            if trimmed.starts_with('[') && trimmed.ends_with(']') {
                let inner = trimmed[1..trimmed.len() - 1].trim().to_ascii_lowercase();
                if let Some(rest) = inner.strip_prefix("station.") {
                    if let Ok(st) = rest.trim().parse::<u8>() {
                        if st <= 31 {
                            current_station = Some(st);
                            let default_trig = cfg.default_trigger.clone();
                            cfg.station_triggers.entry(st).or_insert(default_trig);
                            continue;
                        }
                    }
                }
                current_station = None;
                continue;
            }

            let Some((key, val)) = trimmed.split_once('=') else {
                continue;
            };
            let key = key.trim().to_ascii_lowercase();
            let val = val.trim();

            if let Some(st) = current_station {
                let default_trig = cfg.default_trigger.clone();
                let entry = cfg.station_triggers.entry(st).or_insert(default_trig);
                Self::apply_trigger_kv(entry, &key, val);
                continue;
            }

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
                other => Self::apply_trigger_kv(&mut cfg.default_trigger, other, val),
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
            default_trigger: TriggerConfig {
                auto_enabled: false,
                start_bit_idx: 3, // P003
                start_edge: TriggerEdge::OnRising,
                end_bit_idx: 34, // P042
                end_edge: TriggerEdge::OnFalling,
                disc_bit_idx: Some(5), // P005
                disc_active_on: false,
            },
            station_triggers: BTreeMap::new(),
        };

        let text = cfg.to_ini_string();
        assert!(text.contains("station = 0-2,5"));
        assert!(text.contains("start_bit = P003"));
        assert!(text.contains("end_bit = P042"));
        assert!(text.contains("disc_bit = P005"));
        assert!(text.contains("disc_active = off"));

        let parsed = AppConfig::from_ini_str(&text);
        assert_eq!(parsed, cfg);
    }

    #[test]
    fn per_station_trigger_roundtrip_and_inheritance() {
        let mut cfg = AppConfig {
            host: "192.168.0.24".to_string(),
            port: 8899,
            stations: vec![0, 1, 2, 3],
            poll_ms: 100,
            default_trigger: TriggerConfig {
                auto_enabled: true,
                start_bit_idx: 32, // P040
                start_edge: TriggerEdge::OnRising,
                end_bit_idx: 32, // P040
                end_edge: TriggerEdge::OnFalling,
                disc_bit_idx: None,
                disc_active_on: true,
            },
            station_triggers: BTreeMap::new(),
        };

        let t0 = TriggerConfig {
            auto_enabled: true,
            start_bit_idx: 0, // P000
            start_edge: TriggerEdge::OnRising,
            end_bit_idx: 1, // P001
            end_edge: TriggerEdge::OnFalling,
            disc_bit_idx: Some(6), // P006
            disc_active_on: true,
        };
        let t1 = TriggerConfig {
            auto_enabled: false,
            start_bit_idx: 33, // P041
            start_edge: TriggerEdge::OnFalling,
            end_bit_idx: 34, // P042
            end_edge: TriggerEdge::OnRising,
            disc_bit_idx: None,
            disc_active_on: false,
        };
        cfg.set_trigger_for(0, t0.clone());
        cfg.set_trigger_for(1, t1.clone());

        let text = cfg.to_ini_string();
        assert!(text.contains("[station.0]"));
        assert!(text.contains("[station.1]"));

        let parsed = AppConfig::from_ini_str(&text);
        assert_eq!(parsed.trigger_for(0), t0);
        assert_eq!(parsed.trigger_for(1), t1);
        // Unconfigured station 2 & 3 inherit default_trigger
        assert_eq!(parsed.trigger_for(2), cfg.default_trigger);
        assert_eq!(parsed.trigger_for(3), cfg.default_trigger);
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
        assert_eq!(
            parsed.default_trigger.start_bit_idx,
            def.default_trigger.start_bit_idx
        );
        assert_eq!(
            parsed.default_trigger.end_edge,
            def.default_trigger.end_edge
        );
        // Valid lowercase bit should still parse cleanly
        assert_eq!(
            parsed.default_trigger.end_bit_idx,
            protocol::bit_index("P01A").unwrap()
        );
        // Missing disc_bit / disc_active keep defaults (disabled, active-high)
        assert_eq!(parsed.default_trigger.disc_bit_idx, None);
        assert!(parsed.default_trigger.disc_active_on);
    }

    #[test]
    fn disc_bit_invalid_and_none_values() {
        let ini = "disc_bit = INVALID\r\ndisc_active = bogus\r\n";
        let parsed = AppConfig::from_ini_str(ini);
        assert_eq!(parsed.default_trigger.disc_bit_idx, None);
        assert!(parsed.default_trigger.disc_active_on);

        let ini_none = "disc_bit = p007\r\n[station.1]\r\ndisc_bit = NONE\r\ndisc_active = off\r\n";
        let parsed2 = AppConfig::from_ini_str(ini_none);
        assert_eq!(
            parsed2.default_trigger.disc_bit_idx,
            protocol::bit_index("P007")
        );
        assert_eq!(parsed2.trigger_for(1).disc_bit_idx, None);
        assert!(!parsed2.trigger_for(1).disc_active_on);
    }
}
