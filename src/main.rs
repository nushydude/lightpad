#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod chrome;
mod document;
mod editor;
mod format;
mod window;

fn main() {
    window::run();
}
