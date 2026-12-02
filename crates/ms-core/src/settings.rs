//! Validated settings schema and 1.x legacy color migration (pure domain, zero I/O).

use serde_json::{Map, Value};

use crate::models::{TOOL_SPECS, ToolType, parse_tool_type, tool_spec};

/// Canonical persistent settings state matching `$XDG_CONFIG_HOME/magicscribe/settings.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsData {
    pub show_control_on_start: bool,
    pub last_tool: ToolType,
    sizes: [u32; 6],
    colors: [Option<String>; 6],
}

impl Default for SettingsData {
    fn default() -> Self {
        Self {
            show_control_on_start: true,
            last_tool: ToolType::Pen,
            sizes: [
                TOOL_SPECS[0].default_size,
                TOOL_SPECS[1].default_size,
                TOOL_SPECS[2].default_size,
                TOOL_SPECS[3].default_size,
                TOOL_SPECS[4].default_size,
                TOOL_SPECS[5].default_size,
            ],
            colors: [
                TOOL_SPECS[0].default_color.map(str::to_owned),
                TOOL_SPECS[1].default_color.map(str::to_owned),
                TOOL_SPECS[2].default_color.map(str::to_owned),
                TOOL_SPECS[3].default_color.map(str::to_owned),
                TOOL_SPECS[4].default_color.map(str::to_owned),
                TOOL_SPECS[5].default_color.map(str::to_owned),
            ],
        }
    }
}

fn tool_index(tool: ToolType) -> usize {
    match tool {
        ToolType::Pen => 0,
        ToolType::Eraser => 1,
        ToolType::Line => 2,
        ToolType::Rect => 3,
        ToolType::Circle => 4,
        ToolType::Smooth => 5,
    }
}

/// Validates and normalizes a `#rrggbb` color string to lowercase.
pub fn normalize_color(value: &str) -> Option<String> {
    let candidate = value.trim();
    if candidate.len() == 7
        && candidate.starts_with('#')
        && candidate[1..].bytes().all(|b| b.is_ascii_hexdigit())
    {
        Some(candidate.to_ascii_lowercase())
    } else {
        None
    }
}

/// Migrates MagicScribe 1.x color formats (`#aarrggbb` and `rgba(r,g,b,a)`) into `#rrggbb`.
pub fn migrate_legacy_color(value: &str) -> Option<String> {
    let candidate = value.trim().to_ascii_lowercase();
    if candidate.len() == 9
        && candidate.starts_with('#')
        && candidate[1..].bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Some(format!("#{}", &candidate[3..]));
    }
    if let Some(inner) = candidate
        .strip_prefix("rgba(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
        if parts.len() != 4 {
            return None;
        }
        let r: i32 = parts[0].parse().ok()?;
        let g: i32 = parts[1].parse().ok()?;
        let b: i32 = parts[2].parse().ok()?;
        let alpha: f64 = parts[3].parse().ok()?;
        if (0..=255).contains(&r)
            && (0..=255).contains(&g)
            && (0..=255).contains(&b)
            && (0.0..=1.0).contains(&alpha)
            && alpha.is_finite()
        {
            return Some(format!("#{r:02x}{g:02x}{b:02x}"));
        }
    }
    None
}

fn parse_size_f64(v: f64) -> Option<u32> {
    if v.is_finite() && (1.0..=100.0).contains(&v) {
        Some(v as u32)
    } else {
        None
    }
}

impl SettingsData {
    pub fn tool_size(&self, tool: ToolType) -> u32 {
        self.sizes[tool_index(tool)]
    }

    pub fn tool_color(&self, tool: ToolType) -> Option<&str> {
        self.colors[tool_index(tool)].as_deref()
    }

    pub fn set_last_tool(&mut self, tool: ToolType) -> bool {
        if self.last_tool == tool {
            return false;
        }
        self.last_tool = tool;
        true
    }

    pub fn set_tool_size(&mut self, tool: ToolType, size: f64) -> Option<bool> {
        let normalized = parse_size_f64(size)?;
        let slot = &mut self.sizes[tool_index(tool)];
        if *slot == normalized {
            return Some(false);
        }
        *slot = normalized;
        Some(true)
    }

    pub fn set_tool_color(&mut self, tool: ToolType, color: &str) -> Option<bool> {
        if !tool_spec(tool).supports_color() {
            return None;
        }
        let normalized = normalize_color(color)?;
        let slot = &mut self.colors[tool_index(tool)];
        if slot.as_deref() == Some(normalized.as_str()) {
            return Some(false);
        }
        *slot = Some(normalized);
        Some(true)
    }

    /// Loads settings from a JSON value, falling back per-key to defaults on
    /// invalid or unknown fields, and returns `(SettingsData, migrated_any)`.
    pub fn from_json_value(value: &Value) -> (Self, bool) {
        let mut data = Self::default();
        let Some(obj) = value.as_object() else {
            return (data, false);
        };

        let mut migrated_any = false;
        for (key, raw) in obj {
            match key.as_str() {
                "show_control_on_start" => {
                    if let Some(b) = raw.as_bool() {
                        data.show_control_on_start = b;
                    }
                }
                "last_tool" => {
                    if let Some(s) = raw.as_str()
                        && let Some(tool) = parse_tool_type(s)
                    {
                        data.last_tool = tool;
                    }
                }
                _ => {
                    for spec in TOOL_SPECS {
                        if key == spec.size_key() {
                            if let Some(num) = raw.as_f64()
                                && let Some(size) = parse_size_f64(num)
                            {
                                data.sizes[tool_index(spec.tool_type)] = size;
                            }
                            break;
                        }
                        if spec.color_key() == Some(key.as_str()) {
                            if let Some(s) = raw.as_str() {
                                if let Some(norm) = normalize_color(s) {
                                    data.colors[tool_index(spec.tool_type)] = Some(norm);
                                } else if let Some(migrated) = migrate_legacy_color(s) {
                                    data.colors[tool_index(spec.tool_type)] = Some(migrated);
                                    migrated_any = true;
                                }
                            }
                            break;
                        }
                    }
                }
            }
        }

        (data, migrated_any)
    }

    /// Serializes settings into the exact canonical JSON object layout produced
    /// by Python MagicScribe.
    pub fn to_json_value(&self) -> Value {
        let mut map = Map::new();
        map.insert(
            "show_control_on_start".to_owned(),
            Value::Bool(self.show_control_on_start),
        );
        map.insert(
            "last_tool".to_owned(),
            Value::String(self.last_tool.key().to_owned()),
        );
        for spec in TOOL_SPECS {
            map.insert(
                spec.size_key().to_owned(),
                Value::from(self.tool_size(spec.tool_type)),
            );
            if let Some(color_key) = spec.color_key()
                && let Some(color) = self.tool_color(spec.tool_type)
            {
                map.insert(color_key.to_owned(), Value::String(color.to_owned()));
            }
        }
        Value::Object(map)
    }

    /// Generic key setter matching Python's `Settings.set(key, value)` contract.
    pub fn set_by_key(&mut self, key: &str, value: &Value) -> bool {
        match key {
            "show_control_on_start" => {
                if let Some(b) = value.as_bool() {
                    self.show_control_on_start = b;
                    true
                } else {
                    false
                }
            }
            "last_tool" => {
                if let Some(s) = value.as_str()
                    && let Some(tool) = parse_tool_type(s)
                {
                    self.last_tool = tool;
                    true
                } else {
                    false
                }
            }
            _ => {
                for spec in TOOL_SPECS {
                    if key == spec.size_key() {
                        if let Some(num) = value.as_f64() {
                            return self.set_tool_size(spec.tool_type, num).is_some();
                        }
                        return false;
                    }
                    if spec.color_key() == Some(key) {
                        if let Some(s) = value.as_str() {
                            return self.set_tool_color(spec.tool_type, s).is_some();
                        }
                        return false;
                    }
                }
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn defaults_follow_canonical_tool_specs() {
        let data = SettingsData::default();
        for spec in TOOL_SPECS {
            assert_eq!(data.tool_size(spec.tool_type), spec.default_size);
            assert_eq!(data.tool_color(spec.tool_type), spec.default_color);
        }
        assert_eq!(data.last_tool, ToolType::Pen);
        assert!(data.show_control_on_start);
    }

    #[test]
    fn invalid_file_values_fall_back_to_defaults() {
        let raw = json!({
            "pen_size": "enorme",
            "show_control_on_start": 1,
            "last_tool": "laser",
            "pen_color": "not-a-color",
            "obsolete": 123
        });
        let (data, migrated) = SettingsData::from_json_value(&raw);
        assert!(!migrated);
        assert_eq!(data.tool_size(ToolType::Pen), 5);
        assert!(data.show_control_on_start);
        assert_eq!(data.last_tool, ToolType::Pen);
        assert_eq!(data.tool_color(ToolType::Pen), Some("#ff0000"));
    }

    #[test]
    fn non_object_json_falls_back_to_defaults() {
        let (data, migrated) = SettingsData::from_json_value(&json!([]));
        assert!(!migrated);
        assert_eq!(data.tool_size(ToolType::Pen), 5);
    }

    #[test]
    fn colors_are_normalized_rrggbb_only() {
        let mut data = SettingsData::default();
        assert_eq!(data.set_tool_color(ToolType::Pen, " #AABBCC "), Some(true));
        assert_eq!(data.tool_color(ToolType::Pen), Some("#aabbcc"));
        assert!(data.set_tool_color(ToolType::Pen, "#AABBCCDD").is_none());
        assert!(
            data.set_tool_color(ToolType::Pen, "rgba(12, 34, 56, 0.5)")
                .is_none()
        );
        assert_eq!(data.tool_color(ToolType::Pen), Some("#aabbcc"));
    }

    #[test]
    fn legacy_colors_are_migrated() {
        let raw = json!({
            "pen_color": "rgba(12, 34, 56, 0.5)",
            "line_color": "#80AABBCC"
        });
        let (data, migrated) = SettingsData::from_json_value(&raw);
        assert!(migrated);
        assert_eq!(data.tool_color(ToolType::Pen), Some("#0c2238"));
        assert_eq!(data.tool_color(ToolType::Line), Some("#aabbcc"));
    }

    #[test]
    fn malformed_legacy_colors_fall_back_to_defaults() {
        for bad in [
            "rgba(300, 0, 0, 1)",
            "rgba(1, 2, 3)",
            "rgba(1, 2, 3, 2)",
            "#80aabbcz",
        ] {
            let raw = json!({ "pen_color": bad });
            let (data, migrated) = SettingsData::from_json_value(&raw);
            assert!(!migrated, "unexpected migration for {bad}");
            assert_eq!(data.tool_color(ToolType::Pen), Some("#ff0000"), "{bad}");
        }
    }

    #[test]
    fn last_tool_is_normalized_to_key() {
        let mut data = SettingsData::default();
        assert!(data.set_by_key("last_tool", &json!(" Circle ")));
        assert_eq!(data.last_tool, ToolType::Circle);
    }
}
