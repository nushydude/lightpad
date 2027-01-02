//! An exact undo history for text in which RichEdit loses its place (ADR-0011).
//!
//! It holds the whole text and the steps that led to it, in UTF-16 units, and knows nothing about
//! the control. `editor.rs` decides when it is needed and applies its steps.

use crate::editor::Change;

/// As many steps as RichEdit keeps.
const MAX_STEPS: usize = 256;
/// What the steps may hold together, in UTF-16 units.
const MAX_UNITS: usize = 32 * 1024 * 1024;
const CR: u16 = b'\r' as u16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditKind {
    /// Typed or erased text, which joins the step before it if that is next to it.
    Typing,
    /// Part of an input method's composition, which is one step.
    Composing,
    Command,
}

/// `old` at `start` became `new`; the caret went from `before` to `after`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Step {
    start: usize,
    old: Vec<u16>,
    new: Vec<u16>,
    before: i32,
    after: i32,
    kind: EditKind,
}

/// The text to go to, what differs from the current one, and where the caret goes.
pub struct RestoreSnapshot {
    pub text: Vec<u16>,
    pub change: Change,
    pub caret: i32,
}

pub struct History {
    text: Vec<u16>,
    undo: Vec<Step>,
    redo: Vec<Step>,
    /// Whether the last step takes no more typing.
    sealed: bool,
}

impl History {
    pub fn new(text: Vec<u16>) -> Self {
        Self {
            text,
            undo: Vec::new(),
            redo: Vec::new(),
            sealed: true,
        }
    }

    /// Adds a step before all others. It turned `old` into `new`, the text that the others start at.
    pub fn prepend(&mut self, old: &[u16], new: &[u16], before: i32, after: i32) {
        if let Some(step) = step_between(old, new, before, after, EditKind::Command) {
            self.undo.insert(0, step);
            self.trim();
        }
    }

    pub fn text(&self) -> &[u16] {
        &self.text
    }

    pub fn has_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn has_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    pub fn seal(&mut self) {
        self.sealed = true;
    }

    /// Records the edit that turned the text into `now`, if any.
    pub fn record(&mut self, now: Vec<u16>, before: i32, after: i32, kind: EditKind) {
        let Some(step) = step_between(&self.text, &now, before, after, kind) else {
            return;
        };
        self.push_step(step);
        self.text = now;
        self.trim();
    }

    /// Records an edit whose exact replaced span and new units are already known, avoiding a
    /// full-document copy and diff. Returns `false` if the delta does not fit the current text.
    pub fn record_change(
        &mut self,
        change: Change,
        inserted: &[u16],
        before: i32,
        after: i32,
        kind: EditKind,
    ) -> bool {
        let (Ok(start), Ok(old_end), Ok(new_end)) = (
            usize::try_from(change.start),
            usize::try_from(change.old_end),
            usize::try_from(change.new_end),
        ) else {
            return false;
        };
        if start > old_end
            || old_end > self.text.len()
            || new_end.checked_sub(start) != Some(inserted.len())
        {
            return false;
        }
        let old_slice = &self.text[start..old_end];
        let same = |(a, b): &(&u16, &u16)| a == b;
        let prefix = old_slice.iter().zip(inserted).take_while(same).count();
        let suffix = old_slice[prefix..]
            .iter()
            .rev()
            .zip(inserted[prefix..].iter().rev())
            .take_while(same)
            .count();
        let trim_start = start + prefix;
        let trim_old_end = old_end - suffix;
        let trim_new_end = inserted.len() - suffix;
        if trim_start == trim_old_end && prefix == trim_new_end {
            return true;
        }
        let mut step_start = trim_start;
        let mut step_old_end = trim_old_end;
        let new_mid = &inserted[prefix..trim_new_end];
        let mut step_new = new_mid.to_vec();
        // Match `step_between` + `align`: slide a pure insertion or deletion left to `before.min(after)`
        // when the surrounding units are identical, so repeated Backspaces/typing merge properly.
        if let Ok(at) = usize::try_from(before.min(after)) {
            if at < trim_start {
                if new_mid.is_empty() {
                    let del = trim_old_end - trim_start;
                    if self.text[at + del..trim_old_end] == self.text[at..trim_start] {
                        step_start = at;
                        step_old_end = at + del;
                    }
                } else if trim_start == trim_old_end {
                    let ins = new_mid.len();
                    let unchanged = &self.text[at..trim_start];
                    let new_tail = |i: usize| {
                        if i < unchanged.len() {
                            unchanged[i]
                        } else {
                            new_mid[i - unchanged.len()]
                        }
                    };
                    if (0..unchanged.len()).all(|i| unchanged[i] == new_tail(i + ins)) {
                        step_start = at;
                        step_old_end = at;
                        step_new = (0..ins).map(new_tail).collect();
                    }
                }
            }
        }
        let step = Step {
            start: step_start,
            old: self.text[step_start..step_old_end].to_vec(),
            new: step_new,
            before,
            after,
            kind,
        };
        self.push_step(step);
        self.text.splice(start..old_end, inserted.iter().copied());
        self.trim();
        true
    }

    fn push_step(&mut self, step: Step) {
        let joins = !self.sealed && self.undo.last().is_some_and(|last| joins(last, &step));
        let step = match self.undo.pop_if(|_| joins) {
            Some(last) => merge(last, step, &self.text),
            None => step,
        };
        self.undo.push(step);
        self.redo.clear();
        self.sealed = false;
    }

    fn trim(&mut self) {
        let mut units = 0;
        let kept = self.undo.iter().rev().take(MAX_STEPS).take_while(|step| {
            units += step.old.len() + step.new.len();
            units <= MAX_UNITS
        });
        // The last step always stays.
        let excess = self.undo.len() - kept.count().max(1);
        self.undo.drain(..excess);
    }

    pub fn undo(&mut self) -> Option<RestoreSnapshot> {
        let step = self.undo.pop()?;
        let snapshot = self.apply_step(step.start, step.new.len(), &step.old, step.before);
        self.redo.push(step);
        Some(snapshot)
    }

    pub fn redo(&mut self) -> Option<RestoreSnapshot> {
        let step = self.redo.pop()?;
        let snapshot = self.apply_step(step.start, step.old.len(), &step.new, step.after);
        self.undo.push(step);
        Some(snapshot)
    }

    fn apply_step(
        &mut self,
        start: usize,
        len: usize,
        units: &[u16],
        caret: i32,
    ) -> RestoreSnapshot {
        self.sealed = true;
        self.text.splice(start..start + len, units.iter().copied());
        RestoreSnapshot {
            text: self.text.clone(),
            change: Change {
                start: start as i32,
                old_end: (start + len) as i32,
                new_end: (start + units.len()) as i32,
            },
            caret,
        }
    }
}

/// The step from `old` to `new`, if they differ. It can start or end inside a character, as those
/// outside the first 64K are typed in two halves.
fn step_between(old: &[u16], new: &[u16], before: i32, after: i32, kind: EditKind) -> Option<Step> {
    if old == new {
        return None;
    }
    let same = |(a, b): &(&u16, &u16)| a == b;
    let start = old.iter().zip(new).take_while(same).count();
    let ends = old[start..].iter().rev().zip(new[start..].iter().rev());
    let tail = ends.take_while(same).count();
    let change = Change {
        start: start as i32,
        old_end: (old.len() - tail) as i32,
        new_end: (new.len() - tail) as i32,
    };
    let change = align(change, before.min(after), old, new);
    let [start, old_end, new_end] =
        [change.start, change.old_end, change.new_end].map(|at| at as usize);
    Some(Step {
        start,
        old: old[start..old_end].to_vec(),
        new: new[start..new_end].to_vec(),
        before,
        after,
        kind,
    })
}

/// Moves a pure insertion or deletion to the caret if it could as well have been there: an `a`
/// typed before another `a` looks as if it came after it.
fn align(change: Change, caret: i32, old: &[u16], new: &[u16]) -> Change {
    let [start, old_end, new_end] =
        [change.start, change.old_end, change.new_end].map(|at| at as usize);
    let Ok(at) = usize::try_from(caret) else {
        return change;
    };
    let same = (start == old_end || start == new_end)
        && at < start
        && old[at + (old_end - start)..old_end] == new[at + (new_end - start)..new_end];
    if !same {
        return change;
    }
    let by = change.start - caret;
    Change {
        start: caret,
        old_end: change.old_end - by,
        new_end: change.new_end - by,
    }
}

fn joins(last: &Step, step: &Step) -> bool {
    if last.kind != step.kind {
        return false;
    }
    match step.kind {
        EditKind::Command => false,
        EditKind::Composing => true,
        EditKind::Typing => {
            let inserts = step.old.is_empty() && !step.new.contains(&CR);
            let erases = step.new.is_empty() && !step.old.contains(&CR);
            last.after == step.before
                && ((inserts
                    && !last.new.is_empty()
                    && !last.new.contains(&CR)
                    && last.start + last.new.len() == step.start)
                    || (erases
                        && last.new.is_empty()
                        && (step.start + step.old.len() == last.start || step.start == last.start)))
        }
    }
}

/// Makes one step of two. `between` is the text after the first one.
fn merge(first: Step, second: Step, between: &[u16]) -> Step {
    let first_end = first.start + first.new.len();
    let second_end = second.start + second.old.len();
    let start = first.start.min(second.start);
    let end = first_end.max(second_end);
    let old = [
        &between[start..first.start],
        &first.old,
        &between[first_end..end],
    ];
    let new = [
        &between[start..second.start],
        &second.new,
        &between[second_end..end],
    ];
    Step {
        start,
        old: old.concat(),
        new: new.concat(),
        before: first.before,
        after: second.after,
        kind: second.kind,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn units(text: &str) -> Vec<u16> {
        text.encode_utf16().collect()
    }

    fn walk(
        history: &mut History,
        step: fn(&mut History) -> Option<RestoreSnapshot>,
    ) -> Vec<(String, i32)> {
        std::iter::from_fn(|| step(history))
            .map(|target| (String::from_utf16(&target.text).unwrap(), target.caret))
            .collect()
    }

    fn owned(steps: &[(&str, i32)]) -> Vec<(String, i32)> {
        let own = |&(text, caret): &(&str, i32)| (text.to_owned(), caret);
        steps.iter().map(own).collect()
    }

    #[test]
    fn typing_is_grouped_until_the_caret_moves_or_the_line_ends() {
        let mut history = History::new(units("aab"));
        // Typed before the same letter, then on, then elsewhere, then a new line.
        history.record(units("aaab"), 0, 1, EditKind::Typing);
        history.record(units("axaab"), 1, 2, EditKind::Typing);
        history.record(units("axaabq"), 5, 6, EditKind::Typing);
        history.record(units("axaabq\r"), 6, 7, EditKind::Typing);
        history.record(units("axaabq\rz"), 7, 8, EditKind::Typing);
        history.record(units("axaabq\r"), 8, 7, EditKind::Typing);
        let undone = walk(&mut history, History::undo);
        let undone: Vec<&str> = undone.iter().map(|(text, _)| text.as_str()).collect();
        assert_eq!(undone, ["axaabq\rz", "axaabq\r", "axaabq", "axaab", "aab"]);
        let redone = walk(&mut history, History::redo);
        assert_eq!(redone.last(), Some(&("axaabq\r".to_owned(), 7)));
    }

    #[test]
    fn erasing_and_composing_are_one_step_each() {
        let mut history = History::new(units("one two"));
        history.record(units("one tw"), 7, 6, EditKind::Typing);
        history.record(units("one t"), 6, 5, EditKind::Typing);
        history.record(units("one tk"), 5, 6, EditKind::Composing);
        history.record(units("one tか"), 6, 6, EditKind::Composing);
        history.seal();
        history.record(units("one tかn"), 6, 7, EditKind::Composing);
        assert_eq!(
            walk(&mut history, History::undo),
            owned(&[("one tか", 6), ("one t", 5), ("one two", 7)])
        );
    }

    #[test]
    fn a_new_edit_drops_redo_and_old_steps_go_first() {
        let mut history = History::new(units("0"));
        for step in 1..=MAX_STEPS {
            history.record(units(&step.to_string()), 0, 0, EditKind::Command);
        }
        history.undo();
        assert!(history.has_redo());
        history.record(units("x"), 0, 0, EditKind::Command);
        assert!(!history.has_redo());
        history.record(units("y"), 0, 0, EditKind::Command);
        let undone = walk(&mut history, History::undo);
        assert_eq!(undone.len(), MAX_STEPS);
        assert_eq!(undone.last().unwrap().0, "1");
        history.record(units("1"), 0, 0, EditKind::Command);
        assert!(!history.has_undo(), "nothing changed");
    }

    #[test]
    fn an_emoji_typed_in_halves_is_one_step_and_older_steps_come_first() {
        let mut history = History::new(units("ab😀"));
        history.prepend(&units("a😀"), &units("ab😀"), 1, 2);
        history.prepend(&units("😀"), &units("a😀"), 0, 1);
        let mut now = units("ab😀");
        for (at, unit) in units("😁🏽").into_iter().enumerate() {
            now.insert(2 + at, unit);
            history.record(now.clone(), 2 + at as i32, 3 + at as i32, EditKind::Typing);
        }
        assert_eq!(
            walk(&mut history, History::undo),
            owned(&[("ab😀", 2), ("a😀", 1), ("😀", 0)])
        );
        assert_eq!(
            walk(&mut history, History::redo).last().unwrap().0,
            "ab😁🏽😀"
        );
    }

    #[test]
    fn bl141_seal_splits_adjacent_typing_and_composition_steps() {
        let mut history = History::new(units(""));
        history.record(units("a"), 0, 1, EditKind::Typing);
        history.seal();
        history.record(units("ab"), 1, 2, EditKind::Typing);
        history.seal();
        history.record(units("abあ"), 2, 3, EditKind::Composing);
        history.seal();
        history.record(units("abあい"), 3, 4, EditKind::Composing);
        assert_eq!(
            walk(&mut history, History::undo),
            owned(&[("abあ", 3), ("ab", 2), ("a", 1), ("", 0)])
        );
    }

    #[test]
    fn bl148_prepend_enforces_step_trim_limit() {
        let total = MAX_STEPS + 20;
        let mut history = History::new(units(&format!("v{total}")));
        for i in (0..total).rev() {
            let old = units(&format!("v{i}"));
            let new = units(&format!("v{}", i + 1));
            history.prepend(&old, &new, 0, 1);
        }
        let undone = walk(&mut history, History::undo);
        assert_eq!(undone.len(), MAX_STEPS);
        assert_eq!(undone.last().unwrap().0, "v20");
    }

    #[test]
    fn bl148_record_change_feeds_exact_deltas_and_validates_bounds() {
        let mut history = History::new(units("hello world"));
        // Typing inserts merge just like `record`.
        assert!(history.record_change(
            Change {
                start: 5,
                old_end: 5,
                new_end: 6,
            },
            &units("!"),
            5,
            6,
            EditKind::Typing,
        ));
        assert!(history.record_change(
            Change {
                start: 6,
                old_end: 6,
                new_end: 7,
            },
            &units("?"),
            6,
            7,
            EditKind::Typing,
        ));
        assert_eq!(String::from_utf16(history.text()).unwrap(), "hello!? world");

        // No-op delta succeeds without creating a step.
        assert!(history.record_change(
            Change {
                start: 0,
                old_end: 5,
                new_end: 5,
            },
            &units("hello"),
            0,
            5,
            EditKind::Command,
        ));

        // Out-of-bounds or mismatched length delta returns false and leaves text unchanged.
        assert!(!history.record_change(
            Change {
                start: 0,
                old_end: 99,
                new_end: 1,
            },
            &units("x"),
            0,
            1,
            EditKind::Command,
        ));
        assert!(!history.record_change(
            Change {
                start: 0,
                old_end: 1,
                new_end: 3,
            },
            &units("x"),
            0,
            1,
            EditKind::Command,
        ));

        // Command replacement clears redo and records exact delta.
        history.undo();
        assert!(history.has_redo());
        assert!(history.record_change(
            Change {
                start: 6,
                old_end: 11,
                new_end: 10,
            },
            &units("rust"),
            6,
            10,
            EditKind::Command,
        ));
        assert!(!history.has_redo());
        assert_eq!(String::from_utf16(history.text()).unwrap(), "hello rust");
        assert_eq!(
            walk(&mut history, History::undo),
            owned(&[("hello world", 6)])
        );
    }
}
