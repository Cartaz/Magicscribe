//! Core domain models and canonical tool specifications.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolType {
    Pen,
    Eraser,
    Line,
    Rect,
    Circle,
    Smooth,
}

impl ToolType {
    pub const ALL: [ToolType; 6] = [
        ToolType::Pen,
        ToolType::Eraser,
        ToolType::Line,
        ToolType::Rect,
        ToolType::Circle,
        ToolType::Smooth,
    ];

    pub const fn key(self) -> &'static str {
        match self {
            ToolType::Pen => "pen",
            ToolType::Eraser => "eraser",
            ToolType::Line => "line",
            ToolType::Rect => "rect",
            ToolType::Circle => "circle",
            ToolType::Smooth => "smooth",
        }
    }

    pub const fn size_key(self) -> &'static str {
        match self {
            ToolType::Pen => "pen_size",
            ToolType::Eraser => "eraser_size",
            ToolType::Line => "line_size",
            ToolType::Rect => "rect_size",
            ToolType::Circle => "circle_size",
            ToolType::Smooth => "smooth_size",
        }
    }

    pub const fn color_key(self) -> Option<&'static str> {
        match self {
            ToolType::Pen => Some("pen_color"),
            ToolType::Eraser => None,
            ToolType::Line => Some("line_color"),
            ToolType::Rect => Some("rect_color"),
            ToolType::Circle => Some("circle_color"),
            ToolType::Smooth => Some("smooth_color"),
        }
    }

    pub const fn is_shape(self) -> bool {
        matches!(self, ToolType::Line | ToolType::Rect | ToolType::Circle)
    }

    pub const fn spec(self) -> &'static ToolSpec {
        tool_spec(self)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrawingState {
    Inactive,
    Active,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolSpec {
    pub tool_type: ToolType,
    pub default_size: u32,
    pub default_color: Option<&'static str>,
}

impl ToolSpec {
    pub const fn key(&self) -> &'static str {
        self.tool_type.key()
    }

    pub const fn supports_color(&self) -> bool {
        self.default_color.is_some()
    }

    pub const fn size_key(&self) -> &'static str {
        self.tool_type.size_key()
    }

    pub const fn color_key(&self) -> Option<&'static str> {
        self.tool_type.color_key()
    }
}

pub const TOOL_SPECS: [ToolSpec; 6] = [
    ToolSpec {
        tool_type: ToolType::Pen,
        default_size: 5,
        default_color: Some("#ff0000"),
    },
    ToolSpec {
        tool_type: ToolType::Eraser,
        default_size: 40,
        default_color: None,
    },
    ToolSpec {
        tool_type: ToolType::Line,
        default_size: 3,
        default_color: Some("#27ae60"),
    },
    ToolSpec {
        tool_type: ToolType::Rect,
        default_size: 3,
        default_color: Some("#ff0000"),
    },
    ToolSpec {
        tool_type: ToolType::Circle,
        default_size: 3,
        default_color: Some("#ff8800"),
    },
    ToolSpec {
        tool_type: ToolType::Smooth,
        default_size: 5,
        default_color: Some("#ff0000"),
    },
];

pub const fn tool_spec(tool_type: ToolType) -> &'static ToolSpec {
    match tool_type {
        ToolType::Pen => &TOOL_SPECS[0],
        ToolType::Eraser => &TOOL_SPECS[1],
        ToolType::Line => &TOOL_SPECS[2],
        ToolType::Rect => &TOOL_SPECS[3],
        ToolType::Circle => &TOOL_SPECS[4],
        ToolType::Smooth => &TOOL_SPECS[5],
    }
}

pub const fn tool_label(tool_type: ToolType) -> &'static str {
    match tool_type {
        ToolType::Pen => "Penna",
        ToolType::Eraser => "Gomma",
        ToolType::Line => "Linea",
        ToolType::Rect => "Rett.",
        ToolType::Circle => "Cerchio",
        ToolType::Smooth => "Smuss.",
    }
}

/// Parses a tool identifier (`"pen"`, `" Circle "`, etc.) into a `ToolType`.
pub fn parse_tool_type(value: &str) -> Option<ToolType> {
    match value.trim().to_ascii_lowercase().as_str() {
        "pen" => Some(ToolType::Pen),
        "eraser" => Some(ToolType::Eraser),
        "line" => Some(ToolType::Line),
        "rect" => Some(ToolType::Rect),
        "circle" => Some(ToolType::Circle),
        "smooth" => Some(ToolType::Smooth),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

impl Point {
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Stroke {
    pub id: u64,
    pub tool_type: ToolType,
    pub points: Vec<Point>,
    pub color: String,
    pub size: f64,
}

impl Stroke {
    pub fn new(
        tool_type: ToolType,
        points: Vec<Point>,
        color: impl Into<String>,
        size: f64,
    ) -> Self {
        Self {
            id: 0,
            tool_type,
            points,
            color: color.into(),
            size,
        }
    }

    pub fn is_shape(&self) -> bool {
        self.tool_type.is_shape()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolConfig {
    pub tool_type: ToolType,
    pub color: String,
    pub size: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppState {
    pub drawing_state: DrawingState,
    pub annotations_visible: bool,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            drawing_state: DrawingState::Inactive,
            annotations_visible: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn drawing_state_contains_only_operational_states() {
        let states = [DrawingState::Inactive, DrawingState::Active];
        assert_eq!(states.len(), 2);
        assert_ne!(states[0], states[1]);
    }

    #[test]
    fn tool_specs_cover_each_tool_exactly_once() {
        let types: Vec<ToolType> = TOOL_SPECS.iter().map(|s| s.tool_type).collect();
        assert_eq!(types, ToolType::ALL);
        let keys: HashSet<&str> = TOOL_SPECS.iter().map(|s| s.key()).collect();
        assert_eq!(keys.len(), TOOL_SPECS.len());
        assert!(
            TOOL_SPECS
                .iter()
                .all(|s| (1..=100).contains(&s.default_size))
        );
        let eraser = tool_spec(ToolType::Eraser);
        assert!(!eraser.supports_color());
        assert!(eraser.color_key().is_none());
    }

    #[test]
    fn parse_tool_type_is_defensive() {
        assert_eq!(parse_tool_type("pen"), Some(ToolType::Pen));
        assert_eq!(parse_tool_type(" Circle "), Some(ToolType::Circle));
        assert_eq!(parse_tool_type("RECT"), Some(ToolType::Rect));
        assert_eq!(parse_tool_type("laser"), None);
        assert_eq!(parse_tool_type(""), None);
    }
}
