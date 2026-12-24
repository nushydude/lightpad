# 0011. Own Undo History for Very Long Lines with Emoji

- **Status**: Accepted
- **Date**: 2026-12-23

## Context

RichEdit's undo loses its place in lines near or over 64K UTF-16 units once the text holds characters that join their neighbour, such as emoji sequences and combining accents. Undo and redo then gave wrong text or did nothing, with and without word wrap (BL-109). Lightpad worked around it edit by edit, which made the first undo of most commands right, but not redo, a second undo or typing.

## Decision

- When an edit involves a line of over 48,000 units and characters that join, before or after it, the editor switches to its own history (`src/edit_history.rs`). All other documents keep RichEdit's.
- The switch happens before the edit, while RichEdit's steps are still right. They are undone one by one to copy them, for up to 300 ms, and RichEdit's undo is turned off.
- `Recording` in `src/editor.rs` surrounds every edit. It compares the whole text before and after, so a step holds what really changed.
- Backspace, Delete and Cut in these lines replace a neighbour plus the deleted text with that neighbour, as undo does, because RichEdit's own deletion takes 0.4 s at 300K units and 8 s at 2M (BL-113). Next to characters that join, the keys without a selection are left to RichEdit, which has its own rules there.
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
- Steps that do not fit in the 300 ms of the switch are lost. So are those that RichEdit has already dropped (BL-086).
- Text dragged from one split pane to the other is not seen in advance. If that alone makes such a line, undoing the drop itself is still RichEdit's.
