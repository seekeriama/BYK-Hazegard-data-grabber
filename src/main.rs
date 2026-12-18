// Release: không hiện cửa sổ console trên Windows
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Haze Gard – đo online (RunNumber / RunMinute / 5 vị trí). Phần khởi động nằm ở `launch.rs`.

fn main() {
    hazegard_gui::launch::main_with(hazegard_gui::app::Mode::Online);
}
