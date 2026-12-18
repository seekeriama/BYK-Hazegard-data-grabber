
//! Khởi động an toàn: chương trình chạy giao diện trong một tiến trình con. Nếu driver đồ họa làm
//! tiến trình con sập/thoát lỗi ngay lúc khởi động, tiến trình chính tự thử kiểu đồ họa tiếp theo
//! (DirectX 12 -> Vulkan -> OpenGL) và ghi nhật ký vào hazegard_startup.log.

use chrono::Local;
use crate::app::{self, HazeGardApp, Mode};
use std::io::Write;
use std::process::{Command, exit};
use std::time::{Duration, Instant};

const CHILD_ENV: &str = "HAZEGARD_CHILD_BACKEND";
const EXIT_GRAPHICS_ERROR: i32 = 3;
/// Thoát lỗi trong khoảng thời gian này sau khi mở -> coi là lỗi khởi động đồ họa
const STARTUP_WINDOW: Duration = Duration::from_secs(20);

fn startup_log(line: &str) {
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(app::app_dir().join("hazegard_startup.log")) {
        let _ = writeln!(f, "[{}] {line}", Local::now().format("%Y-%m-%d %H:%M:%S"));
    }
}

/// Ghi lỗi ra hazegard_crash.log và (trên Windows) hiện hộp thoại báo lỗi.
fn report_fatal(msg: &str) {
    let _ = std::fs::write(app::app_dir().join("hazegard_crash.log"), msg);
    eprintln!("{msg}");
    #[cfg(windows)]
    {
        rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Error)
            .set_title("Haze Gard - lỗi")
            .set_description(msg)
            .show();
    }
}

/// Hộp thoại thông báo (không ghi file lỗi).
fn show_info(msg: &str) {
    eprintln!("{msg}");
    #[cfg(windows)]
    {
        rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Info)
            .set_title("Haze Gard")
            .set_description(msg)
            .show();
    }
}

/// Chạy giao diện. Trả về mã thoát.
fn run_gui(as_child: bool) -> i32 {
    if let Ok(b) = std::env::var("HAZEGARD_TEST_ABORT_BACKEND") {
        // chỉ dùng khi thử nghiệm: giả lập driver làm sập tiến trình
        if std::env::var("WGPU_BACKEND").map(|v| v == b).unwrap_or(false) {
            std::process::abort();
        }
    }
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title(app::mode().title())
            .with_inner_size([560.0, 640.0])
            .with_min_inner_size([470.0, 560.0])
            .with_resizable(true),
        ..Default::default()
    };
    match eframe::run_native(app::mode().title(), options, Box::new(|cc| Ok(Box::new(HazeGardApp::new(cc))))) {
        Ok(()) => 0,
        Err(e) => {
            if as_child {
                startup_log(&format!("giao diện lỗi: {e}"));
                EXIT_GRAPHICS_ERROR
            } else {
                report_fatal(&format!(
                    "Không khởi động được giao diện đồ họa:\n{e}\n\nHãy cập nhật driver card màn hình, \
                     hoặc dùng bản Python (hazegard_gui.py)."
                ));
                1
            }
        }
    }
}

const ALL_BACKENDS: [&str; 3] = ["dx12", "vulkan", "gl"];

/// Thứ tự thử kiểu đồ họa đã ghi nhớ (kiểu nào từng làm chương trình sập bị dời xuống cuối).
/// Lưu trong Registry, khoá riêng (không đụng khoá cài đặt).
#[cfg(windows)]
const GFX_REG: &str = "Software\\Pilkington\\HazeGardLoggerGraphics";

fn normalize_order(v: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for b in v.into_iter().chain(ALL_BACKENDS.iter().map(|s| s.to_string())) {
        if ALL_BACKENDS.contains(&b.as_str()) && !out.contains(&b) {
            out.push(b);
        }
    }
    out
}

fn load_order() -> Vec<String> {
    #[cfg(windows)]
    {
        use winreg::{RegKey, enums::HKEY_CURRENT_USER};
        if let Ok(v) = RegKey::predef(HKEY_CURRENT_USER).open_subkey(GFX_REG).and_then(|k| k.get_value::<String, _>("order")) {
            return normalize_order(v.split(',').map(|s| s.trim().to_string()).collect());
        }
    }
    normalize_order(vec![])
}

fn save_order(v: &[String]) {
    #[cfg(windows)]
    {
        use winreg::{RegKey, enums::HKEY_CURRENT_USER};
        if let Ok((k, _)) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(GFX_REG) {
            let _ = k.set_value("order", &v.join(","));
        }
    }
    #[cfg(not(windows))]
    let _ = v;
}

/// Dời kiểu đồ họa vừa làm sập chương trình xuống cuối danh sách.
fn demote(order: &[String], bad: &str) -> Vec<String> {
    let mut v: Vec<String> = order.iter().filter(|b| *b != bad).cloned().collect();
    v.push(bad.to_string());
    v
}

fn lock_path() -> std::path::PathBuf {
    std::env::temp_dir().join("HazeGardLogger.lock")
}

/// Chỉ cho chạy 1 cửa sổ: 2 cửa sổ cùng dùng BYKCommunication.dll sẽ tranh nhau máy i.
/// Giữ khoá (file trong thư mục tạm, không cho ai khác ghi) suốt thời gian chương trình chạy;
/// trong file ghi số tiến trình (PID) để lần mở sau tắt được nếu nó bị kẹt ngầm.
fn single_instance() -> Option<std::fs::File> {
    let mut o = std::fs::OpenOptions::new();
    o.create(true).write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        o.share_mode(1); // FILE_SHARE_READ: tiến trình khác chỉ đọc được PID
    }
    let mut f = o.open(lock_path()).ok()?;
    let _ = f.set_len(0);
    let _ = write!(f, "{}", std::process::id());
    let _ = f.flush();
    Some(f)
}

/// PID của chương trình đang giữ khoá
fn locked_pid() -> Option<u32> {
    // std mở file với chế độ chia sẻ đọc+ghi, nên đọc được dù tiến trình kia đang giữ file
    std::fs::read_to_string(lock_path()).ok()?.trim().parse().ok()
}

/// Hỏi người dùng có tắt chương trình cũ (đang chạy ngầm / bị kẹt) không.
fn ask_kill_old() -> bool {
    #[cfg(windows)]
    {
        rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Warning)
            .set_title("Haze Gard")
            .set_description(
                "Haze Gard đang chạy rồi.\n\n\
                 Nếu KHÔNG thấy cửa sổ Haze Gard nào trên màn hình (chương trình cũ bị kẹt ngầm), \
                 chọn Yes để tắt nó và mở lại.\n\n\
                 Nếu cửa sổ đang mở (bị thu nhỏ / nằm sau cửa sổ khác), chọn No.",
            )
            .set_buttons(rfd::MessageButtons::YesNo)
            .show()
            == rfd::MessageDialogResult::Yes
    }
    #[cfg(not(windows))]
    false
}

/// Tắt hẳn tiến trình cũ (cả tiến trình con), không hiện cửa sổ đen.
fn kill_process_tree(pid: u32) {
    let mut c = Command::new("taskkill");
    c.args(["/F", "/T", "/PID", &pid.to_string()]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let _ = c.status();
}

/// Lấy khoá 1-cửa-sổ; nếu đang có chương trình khác giữ thì hỏi tắt nó.
fn acquire_single_instance() -> Option<std::fs::File> {
    if let Some(f) = single_instance() {
        return Some(f);
    }
    if !ask_kill_old() {
        return None;
    }
    match locked_pid() {
        Some(pid) if pid != std::process::id() => {
            startup_log(&format!("tắt chương trình cũ bị kẹt (PID {pid})"));
            kill_process_tree(pid);
        }
        _ => startup_log("không đọc được PID chương trình cũ"),
    }
    for _ in 0..20 {
        std::thread::sleep(std::time::Duration::from_millis(250));
        if let Some(f) = single_instance() {
            return Some(f);
        }
    }
    show_info("Không tắt được chương trình cũ. Mở Task Manager, tìm hazegard_gui và chọn End task.");
    None
}

fn launcher() -> i32 {
    let backends: Vec<String> = match std::env::var("HAZEGARD_BACKENDS") {
        Ok(v) => v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect(),
        Err(_) => load_order(),
    };
    let mut order = backends.clone();
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            startup_log(&format!("không xác định được đường dẫn chương trình ({e}); chạy trực tiếp"));
            return run_gui(false);
        }
    };
    let mut attempts: Vec<String> = vec![];
    for be in &backends {
        startup_log(&format!("thử kiểu đồ họa: {be}"));
        let t0 = Instant::now();
        let status = Command::new(&exe).env(CHILD_ENV, be).env("WGPU_BACKEND", be).status();
        let elapsed = t0.elapsed();
        match status {
            Ok(s) if s.success() => {
                startup_log(&format!("{be}: đóng bình thường sau {:.0}s", elapsed.as_secs_f32()));
                return 0;
            }
            Ok(s) => {
                let code = s.code().map(|c| format!("{c} (0x{:X})", c as u32)).unwrap_or("bị hệ điều hành chấm dứt".into());
                startup_log(&format!("{be}: thoát lỗi, mã {code}, sau {:.1}s", elapsed.as_secs_f32()));
                order = demote(&order, be);
                save_order(&normalize_order(order.clone()));
                attempts.push(format!("{be}: mã {code}"));
                if elapsed > STARTUP_WINDOW {
                    return 0; // đã chạy được một lúc rồi mới lỗi: không mở lại để tránh bật cửa sổ liên tục
                }
            }
            Err(e) => {
                startup_log(&format!("{be}: không chạy được tiến trình con: {e}"));
                attempts.push(format!("{be}: {e}"));
            }
        }
    }
    report_fatal(&format!(
        "Không khởi động được giao diện với bất kỳ kiểu đồ họa nào:\n{}\n\n\
         Chi tiết trong hazegard_startup.log. Hãy cập nhật driver card màn hình, \
         hoặc dùng bản Python (hazegard_gui.py).",
        attempts.join("\n")
    ));
    1
}

/// Điểm vào chung cho cả 2 chương trình (đo online / Gage R&R).
pub fn main_with(mode: Mode) {
    app::set_mode(mode);
    let is_child = std::env::var_os(CHILD_ENV).is_some();
    std::panic::set_hook(Box::new(move |info| {
        let msg = format!("Lỗi chương trình:\n{info}");
        if is_child {
            let _ = std::fs::write(app::app_dir().join("hazegard_crash.log"), &msg);
        } else {
            report_fatal(&msg);
        }
    }));
    let direct = std::env::args().any(|a| a == "--direct") || std::env::var_os("WGPU_BACKEND").is_some();
    // Tiến trình chính giữ khoá 1-cửa-sổ; tiến trình con (do chính nó mở) không cần.
    let _lock = if is_child { None } else { acquire_single_instance() };
    if !is_child && _lock.is_none() {
        exit(2);
    }
    let code = if is_child {
        run_gui(true)
    } else if direct {
        run_gui(false) // chạy thẳng trong tiến trình này (để gỡ lỗi)
    } else {
        launcher()
    };
    exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn graphics_order() {
        let v = |x: &[&str]| x.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(normalize_order(vec![]), v(&["dx12", "vulkan", "gl"]));
        assert_eq!(normalize_order(v(&["gl", "bogus", "gl"])), v(&["gl", "dx12", "vulkan"]));
        let o = demote(&v(&["dx12", "vulkan", "gl"]), "dx12");
        let o = demote(&o, "vulkan");
        assert_eq!(o, v(&["gl", "dx12", "vulkan"]));
    }
}
