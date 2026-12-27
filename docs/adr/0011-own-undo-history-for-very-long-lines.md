# 0011. Own Undo History for Very Long Lines with Emoji

- **Status**: Accepted
- **Date**: 2026-12-23

## Context

RichEdit's undo loses its place in lines near or over 64K UTF-16 units once the text holds characters that join their neighbour, such as emoji sequences and combining accents. Undo and redo then gave wrong text or did nothing, with and without word wrap (BL-109). Lightpad worked around it edit by edit, which made the first undo of most commands right, but not redo, a second undo or typing.

## Decision

- When an edit involves a line of over 48,000 units and characters that join, before or after it, the editor switches to its own history (`src/edit_history.rs`). Other documents keep RichEdit's, except as follows.
- The first combining mark, U+FE0F (in many emoji), or right-to-left, Thai or Indic character in a control changes RichEdit for good, and it forgets its undo steps then (BL-086). If there are steps to keep, the editor switches to its own history just before that edit, in lines of any length. If there are none, it makes RichEdit change beforehand, unrecorded (`settle`), and RichEdit's history goes on. `changes_rich_edit` lists the characters, as measured. Text that is loaded with one has no steps to lose.
- The switch happens before the edit, while RichEdit's steps are still right. They are undone one by one to copy them, for up to 300 ms, and RichEdit's undo is turned off.
- `Recording` in `src/editor.rs` surrounds every edit. It compares the whole text before and after, so a step holds what really changed.
- Once RichEdit has changed for good, its own deletion is slow in long stretches without white space, such as minified JSON: 0.4 s at 300K units, 2.3 s at 1.5M. Where such a stretch around the caret has 300K units or more, Backspace, Delete, Cut and undo replace a neighbour plus the deleted text with that neighbour (BL-113). That takes 0.35 to 1.5 s at 1.5M. Everywhere else RichEdit deletes by itself, as it is up to ten times faster there (BL-115). Cut always copies first and then deletes in its own step, so that a busy clipboard loses nothing.
- RichEdit has its own rules for what a key removes next to characters that join. To follow them, the key is pressed in a hidden control that holds only the text around the caret, and what went there is removed (`try_deletion`, BL-115). If the text joins without a gap for thousands of units, RichEdit deletes by itself.
- Text dropped from outside that needs this history is refused in the `IRichEditOleCallback` and inserted by a posted message once the drop is over. RichEdit crashes if its undo changes during a drag. A drag inside the text stays RichEdit's, so the history starts when the mouse button goes down on the selection (BL-114).
- `EM_UNDO`, `EM_CANUNDO`, `EM_EMPTYUNDOBUFFER` and the like are answered from this history, so callers do not know which one is in use.
- Undo and redo replace only the changed span, and check the whole text afterwards.
- RichEdit's history returns when everything is undone and the next edit does not need the exact one, or when a document is loaded.

## Alternatives Considered

- **Wrapping the text during edit and undo**: fixed most cases, but took 13 s at 300K units.
- **Suspending RichEdit's undo and returning to its older steps later**: RichEdit drops those steps when text changes meanwhile.
- **Our own history for every document**: comparing the whole text at each key costs time and memory that ordinary documents do not need to spend.

## Consequences

- Undo and redo are exact in these lines, and the caret returns to where it was.
- The editor holds a second copy of such a text. Typing a key takes about 2 ms at 300K units and 12 ms at 2M; undoing typing takes about 35 ms and 0.3 s (release build without LTO, no wrap).
- Steps that do not fit in the 300 ms of the switch are lost, oldest first. In a release build, 60 small steps fit at 200 KB and about 20 at 2 MB.
- The first such character from an input method's composition, or dragged from another pane, still loses the steps before it (BL-116).
- Text dragged from one split pane to the other is not seen in advance. If that alone makes such a line, undoing the drop itself is still RichEdit's.
