#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod accessibility;
mod chrome;
mod commands;
mod diff;
mod document;
mod edit_history;
mod edit_ops;
mod editor;
mod format;
mod highlight;
mod markdown_preview;
mod multi_cursor;
mod ole_drop;
mod picker;
mod search;
mod session;
mod settings;
mod shell_assoc;
#[cfg(test)]
mod test_turn;
mod update;
mod window;

fn main() {
    update::cleanup_old_binary();
    window::run();
}
