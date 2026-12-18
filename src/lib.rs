pub mod app;
pub mod config;
pub mod csvout;
pub mod instrument;
pub mod instrument_i;
pub mod launch;
pub mod protocol;

/// Kết thúc tiến trình ngay lập tức, không chờ thư viện ngoài (BYKCommunication.dll, driver đồ họa) dọn dẹp.
/// Dùng khi bấm Exit / nút X: trước đây tiến trình có thể bị kẹt ngầm khi thoát,
/// làm lần mở sau báo "đang chạy". Chỉ có tác dụng trên Windows.
pub fn hard_exit(code: u32) {
    #[cfg(windows)]
    {
        unsafe extern "system" {
            fn GetCurrentProcess() -> isize;
            fn TerminateProcess(h: isize, code: u32) -> i32;
        }
        unsafe {
            TerminateProcess(GetCurrentProcess(), code);
        }
    }
    #[cfg(not(windows))]
    let _ = code;
}
