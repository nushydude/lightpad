#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod chrome;
mod document;
mod editor;
mod format;
mod highlight;
mod search;
mod update;
mod window;

fn main() {
    update::cleanup_old_binary();
    window::run();
}
