#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod chrome;
mod commands;
mod diff;
mod document;
mod edit_ops;
mod editor;
mod format;
mod highlight;
mod markdown_preview;
mod multi_cursor;
mod picker;
mod search;
mod session;
mod settings;
mod shell_assoc;
mod update;
mod window;

fn main() {
    update::cleanup_old_binary();
    window::run();
}
