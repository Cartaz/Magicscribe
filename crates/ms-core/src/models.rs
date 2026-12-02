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

    pub const fn index(self) -> usize {
        self as usize
    }

    pub const fn is_shape(self) -> bool {
        matches!(self, ToolType::Line | ToolType::Rect | ToolType::Circle)
    }

    pub fn spec(self) -> &'static ToolSpec {
        &TOOL_SPECS[self.index()]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrawingState {
    Inactive,
    Active,
}

/// Everything that distinguishes one tool from another, including its `settings.json` keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolSpec {
    pub tool_type: ToolType,
    pub key: &'static str,
    pub label: &'static str,
    pub size_key: &'static str,
    pub default_size: u32,
    /// `(settings key, default color)`; `None` for tools without a color.
    pub color: Option<(&'static str, &'static str)>,
}

impl ToolSpec {
    pub const fn supports_color(&self) -> bool {
        self.color.is_some()
    }
}

/// Single source of truth for tools, indexed by [`ToolType::index`].
pub static TOOL_SPECS: [ToolSpec; 6] = [
    ToolSpec {
        tool_type: ToolType::Pen,
        key: "pen",
        label: "Penna",
        size_key: "pen_size",
        default_size: 5,
        color: Some(("pen_color", "#ff0000")),
    },
    ToolSpec {
        tool_type: ToolType::Eraser,
        key: "eraser",
        label: "Gomma",
        size_key: "eraser_size",
        default_size: 40,
        color: None,
    },
    ToolSpec {
        tool_type: ToolType::Line,
        key: "line",
        label: "Linea",
        size_key: "line_size",
        default_size: 3,
        color: Some(("line_color", "#27ae60")),
    },
    ToolSpec {
        tool_type: ToolType::Rect,
        key: "rect",
        label: "Rettangolo",
        size_key: "rect_size",
        default_size: 3,
        color: Some(("rect_color", "#ff0000")),
    },
    ToolSpec {
        tool_type: ToolType::Circle,
        key: "circle",
        label: "Cerchio",
        size_key: "circle_size",
        default_size: 3,
        color: Some(("circle_color", "#ff8800")),
    },
    ToolSpec {
        tool_type: ToolType::Smooth,
        key: "smooth",
        label: "Smussato",
        size_key: "smooth_size",
        default_size: 5,
        color: Some(("smooth_color", "#ff0000")),
    },
];

/// Parses a tool identifier (`"pen"`, `" Circle "`, etc.) into a `ToolType`.
pub fn parse_tool_type(value: &str) -> Option<ToolType> {
    let key = value.trim();
    TOOL_SPECS
        .iter()
        .find(|spec| spec.key.eq_ignore_ascii_case(key))
        .map(|spec| spec.tool_type)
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
    fn tool_specs_cover_each_tool_exactly_once() {
        let types: Vec<ToolType> = TOOL_SPECS.iter().map(|s| s.tool_type).collect();
        assert_eq!(types, ToolType::ALL);
        assert!(
            TOOL_SPECS
                .iter()
                .enumerate()
                .all(|(i, s)| s.tool_type.index() == i)
        );
        let keys: HashSet<&str> = TOOL_SPECS.iter().map(|s| s.key).collect();
        assert_eq!(keys.len(), TOOL_SPECS.len());
        assert!(
            TOOL_SPECS
                .iter()
                .all(|s| (1..=100).contains(&s.default_size))
        );
        assert!(!ToolType::Eraser.spec().supports_color());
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
