//! Stroke history with bounded undo/redo depth (including undoable `ClearAll`).

use crate::models::Stroke;

pub const UNDO_MAX_DEPTH: usize = 50;

#[derive(Debug, Clone)]
enum Operation {
    AddStroke(Stroke),
    ClearAll(Vec<Stroke>),
}

/// Owns visible strokes and a bounded undo/redo stack.
///
/// `max_depth` limits only how many operations can be undone: strokes older
/// than the undo window remain visible on screen, they simply cannot be undone.
#[derive(Debug, Clone)]
pub struct StrokeManager {
    strokes: Vec<Stroke>,
    undo_stack: Vec<Operation>,
    redo_stack: Vec<Operation>,
    max_depth: usize,
    next_stroke_id: u64,
}

impl Default for StrokeManager {
    fn default() -> Self {
        Self::new(UNDO_MAX_DEPTH)
    }
}

impl StrokeManager {
    pub fn new(max_depth: usize) -> Self {
        Self {
            strokes: Vec::new(),
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            max_depth,
            next_stroke_id: 1,
        }
    }

    pub fn add_stroke(&mut self, mut stroke: Stroke) -> u64 {
        if stroke.id == 0 {
            stroke.id = self.next_stroke_id;
            self.next_stroke_id += 1;
        }
        let id = stroke.id;
        self.strokes.push(stroke.clone());
        self.record(Operation::AddStroke(stroke));
        id
    }

    /// Clears all visible strokes as a single undoable operation.
    /// Returns `false` (no-op, preserving redo stack) if canvas is already empty.
    pub fn clear_all(&mut self) -> bool {
        if self.strokes.is_empty() {
            return false;
        }
        let cleared = std::mem::take(&mut self.strokes);
        self.record(Operation::ClearAll(cleared));
        true
    }

    pub fn undo(&mut self) -> bool {
        let Some(op) = self.undo_stack.pop() else {
            return false;
        };
        match &op {
            Operation::AddStroke(_) => {
                self.strokes.pop();
            }
            Operation::ClearAll(cleared) => {
                self.strokes = cleared.clone();
            }
        }
        self.redo_stack.push(op);
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(op) = self.redo_stack.pop() else {
            return false;
        };
        match &op {
            Operation::AddStroke(stroke) => {
                self.strokes.push(stroke.clone());
            }
            Operation::ClearAll(_) => {
                self.strokes.clear();
            }
        }
        self.undo_stack.push(op);
        true
    }

    pub fn strokes(&self) -> &[Stroke] {
        &self.strokes
    }

    pub fn get_strokes(&self) -> Vec<Stroke> {
        self.strokes.clone()
    }

    pub fn stroke_count(&self) -> usize {
        self.strokes.len()
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    fn record(&mut self, op: Operation) {
        self.undo_stack.push(op);
        self.redo_stack.clear();
        if self.undo_stack.len() > self.max_depth {
            let excess = self.undo_stack.len() - self.max_depth;
            self.undo_stack.drain(..excess);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{Point, ToolType};

    fn make_stroke(x: f64) -> Stroke {
        Stroke::new(ToolType::Pen, vec![Point::new(x, 0.0)], "#ff0000", 5.0)
    }

    #[test]
    fn add_and_count() {
        let mut sm = StrokeManager::default();
        assert_eq!(sm.stroke_count(), 0);
        sm.add_stroke(make_stroke(0.0));
        assert_eq!(sm.stroke_count(), 1);
    }

    #[test]
    fn undo_redo_cycle() {
        let mut sm = StrokeManager::default();
        sm.add_stroke(make_stroke(1.0));
        let expected = sm.get_strokes();

        assert!(sm.undo());
        assert_eq!(sm.stroke_count(), 0);
        assert!(sm.can_redo());

        assert!(sm.redo());
        assert_eq!(sm.get_strokes(), expected);
        assert!(!sm.can_redo());
    }

    #[test]
    fn undo_and_redo_on_empty_history_are_noops() {
        let mut sm = StrokeManager::default();
        assert!(!sm.undo());
        assert!(!sm.redo());
    }

    #[test]
    fn add_clears_redo_stack() {
        let mut sm = StrokeManager::default();
        sm.add_stroke(make_stroke(1.0));
        sm.undo();
        assert!(sm.can_redo());
        sm.add_stroke(make_stroke(2.0));
        assert!(!sm.can_redo());
    }

    #[test]
    fn clear_all_is_undoable_and_redoable() {
        let mut sm = StrokeManager::default();
        sm.add_stroke(make_stroke(1.0));
        sm.add_stroke(make_stroke(2.0));
        let both = sm.get_strokes();
        let first_only = vec![both[0].clone()];

        assert!(sm.clear_all());
        assert_eq!(sm.stroke_count(), 0);

        assert!(sm.undo());
        assert_eq!(sm.get_strokes(), both);

        assert!(sm.redo());
        assert_eq!(sm.stroke_count(), 0);

        sm.undo();
        sm.undo();
        assert_eq!(sm.get_strokes(), first_only);
    }

    #[test]
    fn clear_all_without_strokes_records_nothing() {
        let mut sm = StrokeManager::default();
        assert!(!sm.clear_all());
        assert!(!sm.can_undo());
    }

    #[test]
    fn undo_depth_never_hides_visible_strokes() {
        let mut sm = StrokeManager::new(3);
        for i in 0..5 {
            sm.add_stroke(make_stroke(i as f64));
        }
        let all = sm.get_strokes();
        assert_eq!(all.len(), 5);

        let mut undone = 0;
        while sm.undo() {
            undone += 1;
        }
        assert_eq!(undone, 3);
        assert_eq!(sm.get_strokes(), all[..2].to_vec());
    }

    #[test]
    fn default_depth_keeps_more_than_fifty_strokes_visible() {
        let mut sm = StrokeManager::default();
        let first_id = sm.add_stroke(make_stroke(-1.0));
        for i in 0..(UNDO_MAX_DEPTH + 10) {
            sm.add_stroke(make_stroke(i as f64));
        }
        assert_eq!(sm.stroke_count(), UNDO_MAX_DEPTH + 11);
        assert_eq!(sm.strokes()[0].id, first_id);
    }

    #[test]
    fn get_strokes_returns_copy() {
        let mut sm = StrokeManager::default();
        sm.add_stroke(make_stroke(1.0));
        let mut snapshot = sm.get_strokes();
        snapshot.clear();
        assert_eq!(sm.stroke_count(), 1);
    }

    #[test]
    fn clear_all_on_empty_canvas_keeps_redo_available() {
        let mut sm = StrokeManager::default();
        sm.add_stroke(make_stroke(1.0));
        let expected = sm.get_strokes();
        sm.undo();

        assert!(!sm.clear_all());
        assert!(sm.redo());
        assert_eq!(sm.get_strokes(), expected);
    }
}
