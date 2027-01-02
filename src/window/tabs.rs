//! Tabs: their state, opening and reloading files, paging, moving and closing.

mod hibernate;
mod io_restore;
mod lifecycle;
mod mode;
mod reorder_close;
mod state;
#[cfg(test)]
mod tests;

pub(super) use io_restore::{file_label, fill_draft_tab, fill_tab, restore_scroll_top};
#[cfg(test)]
pub(super) use io_restore::{load, load_with_preferred_encoding};
pub(super) use mode::{
    ClosedTab, DraftFile, Loaded, Mode, OpenBatch, ReloadSpec, Restored, restored_text,
};
pub(super) use reorder_close::build_tab_picker;
#[cfg(test)]
pub(super) use reorder_close::untitled_tab_label;
pub(super) use state::Tab;
