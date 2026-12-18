// Release: không hiện cửa sổ console trên Windows
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Haze Gard – đo mẫu Gage R&R (Operator / Group / Repeat / Number of samples),
//! ghi gagerr_hazegard_<yyyymmdd>.csv. Dùng chung cài đặt, kết nối máy và offset với bản đo online.

fn main() {
    hazegard_gui::launch::main_with(hazegard_gui::app::Mode::GageRR);
}
