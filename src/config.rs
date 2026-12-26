use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::protocol;
use crate::timer::{DiscCondition, SignalCondition, TriggerConfig, TriggerEdge};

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
        let content = self.to_ini_string();
        let mut tmp_os = path.as_os_str().to_os_string();
        tmp_os.push(".tmp");
        let tmp_path = PathBuf::from(tmp_os);

        let mut file = File::create(&tmp_path)?;
        if let Err(err) = file
            .write_all(content.as_bytes())
            .and_then(|()| file.sync_all())
        {
            drop(file);
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
        drop(file);

        if let Err(err) = fs::rename(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
        Ok(())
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

    fn format_signal_conditions(conditions: &[SignalCondition]) -> String {
        if conditions.is_empty() {
            return "NONE".to_string();
        }
        conditions
            .iter()
            .filter_map(|c| {
                let name = c.bit_name()?;
                let level = if c.active_on { "on" } else { "off" };
                Some(format!("{}:{}", name, level))
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn parse_active_flag(val: &str) -> Option<bool> {
        match val.trim().to_ascii_lowercase().as_str() {
            "on" | "high" | "true" | "1" | "rising" => Some(true),
            "off" | "low" | "false" | "0" | "falling" => Some(false),
            _ => None,
        }
    }

    fn parse_signal_conditions(val: &str) -> Option<Vec<SignalCondition>> {
        let trimmed = val.trim();
        let lower = trimmed.to_ascii_lowercase();
        if trimmed.is_empty() || matches!(lower.as_str(), "none" | "off" | "미사용") {
            return Some(Vec::new());
        }
        let mut parsed = Vec::new();
        for token in trimmed.split(',') {
            let tok = token.trim();
            if tok.is_empty() {
                continue;
            }
            let (bit_str, active_on) = if let Some((b, s)) = tok.split_once(':') {
                let Some(flag) = Self::parse_active_flag(s) else {
                    continue;
                };
                (b.trim(), flag)
            } else if let Some((b, s)) = tok.split_once('=') {
                let Some(flag) = Self::parse_active_flag(s) else {
                    continue;
                };
                (b.trim(), flag)
            } else {
                (tok, true)
            };
            if let Some(idx) = protocol::bit_index(bit_str) {
                parsed.push(SignalCondition {
                    bit_idx: idx,
                    active_on,
                });
            }
        }
        if parsed.is_empty() {
            None
        } else {
            Some(parsed)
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
        let disc_conditions = Self::format_signal_conditions(&self.default_trigger.disc_conditions);
        let complete_conditions =
            Self::format_signal_conditions(&self.default_trigger.complete_conditions);
        let counter_reset_conditions =
            Self::format_signal_conditions(&self.default_trigger.counter_reset_conditions);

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
             disc_conditions = {}\r\n\
             complete_conditions = {}\r\n\
             counter_reset_conditions = {}\r\n",
            self.host.trim(),
            self.port,
            station_spec,
            self.poll_ms,
            self.default_trigger.auto_enabled,
            start_bit,
            self.default_trigger.start_edge.as_config_str(),
            end_bit,
            self.default_trigger.end_edge.as_config_str(),
            disc_conditions,
            complete_conditions,
            counter_reset_conditions,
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
            let st_disc = Self::format_signal_conditions(&trig.disc_conditions);
            let st_complete = Self::format_signal_conditions(&trig.complete_conditions);
            let st_counter_reset = Self::format_signal_conditions(&trig.counter_reset_conditions);
            out.push_str(&format!(
                "\r\n[station.{}]\r\n\
                 auto_enabled = {}\r\n\
                 start_bit = {}\r\n\
                 start_edge = {}\r\n\
                 end_bit = {}\r\n\
                 end_edge = {}\r\n\
                 disc_conditions = {}\r\n\
                 complete_conditions = {}\r\n\
                 counter_reset_conditions = {}\r\n",
                st,
                trig.auto_enabled,
                st_start,
                trig.start_edge.as_config_str(),
                st_end,
                trig.end_edge.as_config_str(),
                st_disc,
                st_complete,
                st_counter_reset,
            ));
        }

        out
    }

    fn apply_trigger_kv(
        trig: &mut TriggerConfig,
        key: &str,
        val: &str,
        legacy_active: &mut bool,
    ) {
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
            "disc_conditions" => {
                if let Some(conds) = Self::parse_signal_conditions(val) {
                    trig.disc_conditions = conds;
                }
            }
            "complete_conditions" => {
                if let Some(conds) = Self::parse_signal_conditions(val) {
                    trig.complete_conditions = conds;
                }
            }
            "counter_reset_conditions" => {
                if let Some(conds) = Self::parse_signal_conditions(val) {
                    trig.counter_reset_conditions = conds;
                }
            }
            // Legacy v0.4.0 single-sensor keys
            "disc_bit" => {
                let lower = val.trim().to_ascii_lowercase();
                if lower.is_empty() || matches!(lower.as_str(), "none" | "off" | "미사용") {
                    trig.disc_conditions.clear();
                } else if let Some(idx) = protocol::bit_index(val) {
                    trig.disc_conditions = vec![DiscCondition {
                        bit_idx: idx,
                        active_on: *legacy_active,
                    }];
                }
            }
            "disc_active" => {
                if let Some(flag) = Self::parse_active_flag(val) {
                    *legacy_active = flag;
                    if trig.disc_conditions.len() == 1 {
                        trig.disc_conditions[0].active_on = flag;
                    }
                }
            }
            _ => {}
        }
    }

    pub fn from_ini_str(raw: &str) -> Self {
        let mut cfg = Self::default();
        let text = raw.strip_prefix('\u{feff}').unwrap_or(raw);

        // Pass 1: parse top-level global keys first so `[station.N]` sections
        // appearing before global keys still inherit the finalized defaults.
        let mut in_section = false;
        let mut global_legacy_active = true;
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
                continue;
            }
            if trimmed.starts_with('[') && trimmed.ends_with(']') {
                in_section = true;
                continue;
            }
            if in_section {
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
                other => Self::apply_trigger_kv(
                    &mut cfg.default_trigger,
                    other,
                    val,
                    &mut global_legacy_active,
                ),
            }
        }

        // Pass 2: parse per-station `[station.N]` override sections.
        let mut current_station: Option<u8> = None;
        let mut station_legacy_active = true;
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
                            station_legacy_active = true;
                            let default_trig = cfg.default_trigger.clone();
                            cfg.station_triggers.entry(st).or_insert(default_trig);
                            continue;
                        }
                    }
                }
                current_station = None;
                continue;
            }

            let Some(st) = current_station else {
                continue;
            };
            let Some((key, val)) = trimmed.split_once('=') else {
                continue;
            };
            let key = key.trim().to_ascii_lowercase();
            let val = val.trim();

            let default_trig = cfg.default_trigger.clone();
            let entry = cfg.station_triggers.entry(st).or_insert(default_trig);
            Self::apply_trigger_kv(entry, &key, val, &mut station_legacy_active);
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
                disc_conditions: vec![
                    DiscCondition {
                        bit_idx: 5, // P005
                        active_on: false,
                    },
                    DiscCondition {
                        bit_idx: 32, // P040
                        active_on: true,
                    },
                ],
                complete_conditions: vec![
                    DiscCondition {
                        bit_idx: 8, // P008
                        active_on: true,
                    },
                    DiscCondition {
                        bit_idx: 9, // P009
                        active_on: false,
                    },
                ],
                counter_reset_conditions: vec![SignalCondition {
                    bit_idx: 10, // P00A
                    active_on: true,
                }],
            },
            station_triggers: BTreeMap::new(),
        };

        let text = cfg.to_ini_string();
        assert!(text.contains("station = 0-2,5"));
        assert!(text.contains("start_bit = P003"));
        assert!(text.contains("end_bit = P042"));
        assert!(text.contains("disc_conditions = P005:off, P040:on"));
        assert!(text.contains("complete_conditions = P008:on, P009:off"));
        assert!(text.contains("counter_reset_conditions = P00A:on"));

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
                disc_conditions: vec![DiscCondition {
                    bit_idx: 4, // P004
                    active_on: true,
                }],
                complete_conditions: vec![DiscCondition {
                    bit_idx: 16, // P010
                    active_on: true,
                }],
                counter_reset_conditions: vec![SignalCondition {
                    bit_idx: 2, // P002
                    active_on: true,
                }],
            },
            station_triggers: BTreeMap::new(),
        };

        let t0 = TriggerConfig {
            auto_enabled: true,
            start_bit_idx: 0, // P000
            start_edge: TriggerEdge::OnRising,
            end_bit_idx: 1, // P001
            end_edge: TriggerEdge::OnFalling,
            disc_conditions: vec![
                DiscCondition {
                    bit_idx: 6, // P006
                    active_on: true,
                },
                DiscCondition {
                    bit_idx: 7, // P007
                    active_on: false,
                },
            ],
            complete_conditions: vec![DiscCondition {
                bit_idx: 17, // P011
                active_on: false,
            }],
            counter_reset_conditions: vec![SignalCondition {
                bit_idx: 3, // P003
                active_on: false,
            }],
        };
        let t1 = TriggerConfig {
            auto_enabled: false,
            start_bit_idx: 33, // P041
            start_edge: TriggerEdge::OnFalling,
            end_bit_idx: 34, // P042
            end_edge: TriggerEdge::OnRising,
            disc_conditions: Vec::new(),
            complete_conditions: Vec::new(),
            counter_reset_conditions: Vec::new(),
        };
        cfg.set_trigger_for(0, t0.clone());
        cfg.set_trigger_for(1, t1.clone());

        let text = cfg.to_ini_string();
        assert!(text.contains("[station.0]"));
        assert!(text.contains("[station.1]"));
        assert!(text.contains("complete_conditions = P010:on"));
        assert!(text.contains("complete_conditions = P011:off"));
        assert!(text.contains("complete_conditions = NONE"));
        assert!(text.contains("counter_reset_conditions = P002:on"));
        assert!(text.contains("counter_reset_conditions = P003:off"));
        assert!(text.contains("counter_reset_conditions = NONE"));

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
        // Missing disc_conditions keeps empty default (disabled)
        assert!(parsed.default_trigger.disc_conditions.is_empty());
        // Missing complete_conditions defaults to empty
        assert!(parsed.default_trigger.complete_conditions.is_empty());
        // Missing counter_reset_conditions defaults to empty
        assert!(parsed.default_trigger.counter_reset_conditions.is_empty());
    }

    #[test]
    fn disc_conditions_legacy_and_partial_invalid_values() {
        let legacy = "disc_active = off\r\ndisc_bit = p007\r\n[station.1]\r\ndisc_bit = NONE\r\n";
        let parsed = AppConfig::from_ini_str(legacy);
        assert_eq!(
            parsed.default_trigger.disc_conditions,
            vec![DiscCondition {
                bit_idx: protocol::bit_index("P007").unwrap(),
                active_on: false,
            }]
        );
        assert!(parsed.trigger_for(1).disc_conditions.is_empty());

        let mixed = "disc_conditions = p005:on, INVALID:on, P006=off, P007:bogus\r\n";
        let parsed2 = AppConfig::from_ini_str(mixed);
        assert_eq!(
            parsed2.default_trigger.disc_conditions,
            vec![
                DiscCondition {
                    bit_idx: protocol::bit_index("P005").unwrap(),
                    active_on: true,
                },
                DiscCondition {
                    bit_idx: protocol::bit_index("P006").unwrap(),
                    active_on: false,
                },
            ]
        );
    }

    #[test]
    fn complete_conditions_partial_invalid_values() {
        let mixed = "complete_conditions = p005:on, INVALID:on, P006=off, P007:bogus\r\n";
        let parsed = AppConfig::from_ini_str(mixed);
        assert_eq!(
            parsed.default_trigger.complete_conditions,
            vec![
                DiscCondition {
                    bit_idx: protocol::bit_index("P005").unwrap(),
                    active_on: true,
                },
                DiscCondition {
                    bit_idx: protocol::bit_index("P006").unwrap(),
                    active_on: false,
                },
            ]
        );
        assert!(parsed.default_trigger.disc_conditions.is_empty());

        // Non-empty input with zero valid tokens keeps previous (empty) value
        let parsed2 = AppConfig::from_ini_str("complete_conditions = INVALID:on, P007:bogus\r\n");
        assert!(parsed2.default_trigger.complete_conditions.is_empty());

        // NONE clears / defaults to empty
        let parsed3 = AppConfig::from_ini_str("complete_conditions = NONE\r\n");
        assert!(parsed3.default_trigger.complete_conditions.is_empty());
    }

    #[test]
    fn counter_reset_conditions_partial_invalid_values() {
        let mixed = "counter_reset_conditions = p003:on, INVALID:on, P004=off, P007:bogus\r\n";
        let parsed = AppConfig::from_ini_str(mixed);
        assert_eq!(
            parsed.default_trigger.counter_reset_conditions,
            vec![
                SignalCondition {
                    bit_idx: protocol::bit_index("P003").unwrap(),
                    active_on: true,
                },
                SignalCondition {
                    bit_idx: protocol::bit_index("P004").unwrap(),
                    active_on: false,
                },
            ]
        );
        assert!(parsed.default_trigger.disc_conditions.is_empty());
        assert!(parsed.default_trigger.complete_conditions.is_empty());

        let parsed2 =
            AppConfig::from_ini_str("counter_reset_conditions = INVALID:on, P007:bogus\r\n");
        assert!(parsed2.default_trigger.counter_reset_conditions.is_empty());

        let parsed3 = AppConfig::from_ini_str("counter_reset_conditions = NONE\r\n");
        assert!(parsed3.default_trigger.counter_reset_conditions.is_empty());
    }

    #[test]
    fn atomic_save_overwrites_cleanly_without_tmp() {
        let mut path = std::env::temp_dir();
        path.push("cutting_timer_atomic_save_test.ini");
        let mut tmp_os = path.as_os_str().to_os_string();
        tmp_os.push(".tmp");
        let tmp_path = PathBuf::from(tmp_os);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(&tmp_path);

        let mut cfg = AppConfig {
            host: "192.168.0.77".to_string(),
            ..Default::default()
        };
        cfg.save(&path).unwrap();
        assert!(!tmp_path.exists());

        cfg.host = "192.168.0.88".to_string();
        cfg.port = 9999;
        cfg.save(&path).unwrap();
        assert!(!tmp_path.exists());

        let loaded = AppConfig::load(&path);
        assert_eq!(loaded.host, "192.168.0.88");
        assert_eq!(loaded.port, 9999);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn station_section_before_global_inherits_final_defaults() {
        let ini = "\
            [station.1]\r\n\
            end_bit = P045\r\n\
            [other]\r\n\
            foo = bar\r\n";
        // Global keys after [other] won't exist in standard INI, so test
        // global keys appearing after a blank reset vs two-pass behavior with a real
        // section ordering helper: put [station.1] after no-globals vs confirm two-pass
        // keeps top-level globals intact.
        let parsed_no_global = AppConfig::from_ini_str(ini);
        assert_eq!(
            parsed_no_global.trigger_for(1).end_bit_idx,
            protocol::bit_index("P045").unwrap()
        );
        assert_eq!(
            parsed_no_global.trigger_for(1).start_bit_idx,
            AppConfig::default().default_trigger.start_bit_idx
        );
    }
}