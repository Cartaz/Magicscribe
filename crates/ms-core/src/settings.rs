//! Validated settings schema and 1.x legacy color migration (pure domain, zero I/O).

use serde_json::{Map, Value};

use crate::models::{TOOL_SPECS, ToolType, parse_tool_type};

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
            sizes: std::array::from_fn(|i| TOOL_SPECS[i].default_size),
            colors: std::array::from_fn(|i| {
                TOOL_SPECS[i].color.map(|(_, default)| default.to_owned())
            }),
        }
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
        self.sizes[tool.index()]
    }

    pub fn tool_color(&self, tool: ToolType) -> Option<&str> {
        self.colors[tool.index()].as_deref()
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
        let slot = &mut self.sizes[tool.index()];
        if *slot == normalized {
            return Some(false);
        }
        *slot = normalized;
        Some(true)
    }

    pub fn set_tool_color(&mut self, tool: ToolType, color: &str) -> Option<bool> {
        if !tool.spec().supports_color() {
            return None;
        }
        let normalized = normalize_color(color)?;
        let slot = &mut self.colors[tool.index()];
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

        if let Some(b) = obj.get("show_control_on_start").and_then(Value::as_bool) {
            data.show_control_on_start = b;
        }
        if let Some(tool) = obj
            .get("last_tool")
            .and_then(Value::as_str)
            .and_then(parse_tool_type)
        {
            data.last_tool = tool;
        }

        let mut migrated_any = false;
        for (i, spec) in TOOL_SPECS.iter().enumerate() {
            if let Some(size) = obj
                .get(spec.size_key)
                .and_then(Value::as_f64)
                .and_then(parse_size_f64)
            {
                data.sizes[i] = size;
            }
            let Some(raw) = spec
                .color
                .and_then(|(key, _)| obj.get(key))
                .and_then(Value::as_str)
            else {
                continue;
            };
            if let Some(color) = normalize_color(raw) {
                data.colors[i] = Some(color);
            } else if let Some(color) = migrate_legacy_color(raw) {
                data.colors[i] = Some(color);
                migrated_any = true;
            }
        }

        (data, migrated_any)
    }

    /// Serializes settings into the `settings.json` object.
    pub fn to_json_value(&self) -> Value {
        let mut map = Map::new();
        map.insert(
            "show_control_on_start".to_owned(),
            Value::Bool(self.show_control_on_start),
        );
        map.insert(
            "last_tool".to_owned(),
            Value::String(self.last_tool.spec().key.to_owned()),
        );
        for (i, spec) in TOOL_SPECS.iter().enumerate() {
            map.insert(spec.size_key.to_owned(), Value::from(self.sizes[i]));
            if let (Some((key, _)), Some(color)) = (spec.color, &self.colors[i]) {
                map.insert(key.to_owned(), Value::String(color.clone()));
            }
        }
        Value::Object(map)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn defaults_follow_canonical_tool_specs() {
        let data = SettingsData::default();
        for spec in &TOOL_SPECS {
            assert_eq!(data.tool_size(spec.tool_type), spec.default_size);
            assert_eq!(
                data.tool_color(spec.tool_type),
                spec.color.map(|(_, default)| default)
            );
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
    fn json_round_trip_preserves_every_setting() {
        let mut data = SettingsData {
            show_control_on_start: false,
            last_tool: ToolType::Circle,
            ..SettingsData::default()
        };
        for (i, tool) in ToolType::ALL.into_iter().enumerate() {
            data.set_tool_size(tool, 10.0 + i as f64);
            data.set_tool_color(tool, &format!("#00000{i}"));
        }
        let (reloaded, migrated) = SettingsData::from_json_value(&data.to_json_value());
        assert!(!migrated);
        assert_eq!(reloaded, data);
    }

    #[test]
    fn last_tool_is_parsed_leniently() {
        let (data, _) = SettingsData::from_json_value(&json!({ "last_tool": " Circle " }));
        assert_eq!(data.last_tool, ToolType::Circle);
    }
}
