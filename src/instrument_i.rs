//! Máy BYK haze-gard i (USB / mạng) qua BYKCommunication.dll (bản 32-bit).
//! Giao thức (lệnh XML, mã lệnh, mã sự kiện) lấy theo phần mềm gốc Client_HazeGard.exe.
//! Phần giao tiếp DLL nằm sau trait `ByKApi` để kiểm thử bằng máy giả.

use crate::instrument::{Device, Event};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const INIT_NAME: &str = "BykGardnerInstrumentUnits";
pub const INIT_KEY: &str = "BYKUnits81!654";

pub const EV_ADD: i32 = 1;
pub const EV_REMOVE: i32 = 2;
pub const EV_STATUS: i32 = 4;

pub const ST_BUSY: i32 = -2147483237;
pub const ST_MEASURE_END: i32 = -2147483236; // đo xong -> đọc kết quả (lệnh 403)
pub const ST_ONLINE_END: i32 = -2147483235;
pub const ST_PORT_HAZE: i32 = -2147483234;
pub const ST_PORT_CLARITY: i32 = -2147483233;
pub const ST_NO_PORT: i32 = -2147483360;
pub const EVENT_IDS: [i32; 6] = [ST_BUSY, ST_MEASURE_END, ST_ONLINE_END, ST_PORT_HAZE, ST_PORT_CLARITY, ST_NO_PORT];

pub const CMD_DEVICE_INFO: i32 = 4;
pub const CMD_START_ONLINE: i32 = 400;
pub const CMD_STOP_ONLINE: i32 = 401;
pub const CMD_READ_ONLINE: i32 = 403;

pub const SCALE_TRANSMISSION_C: i64 = 500;
pub const SCALE_HAZE_C: i64 = 501;

const BUF: usize = 5 * 1024 * 1024;

/// Nghỉ trước khi thử lại khi máy không trả lời kịp
#[cfg(not(test))]
const RETRY_PAUSE: std::time::Duration = std::time::Duration::from_millis(1500);
#[cfg(test)]
const RETRY_PAUSE: std::time::Duration = std::time::Duration::from_millis(10);

/// Canh chừng máy treo. Máy treo thì chính lúc đó máy không trả lời lệnh nào (lỗi 510) nhưng
/// đóng/mở lại chương trình (giải phóng rồi khởi tạo lại DLL) thì máy chạy lại bình thường.
/// Watchdog làm đúng việc đó tự động, không cần người đứng máy tắt chương trình.
#[derive(Debug, Clone, Copy)]
pub struct Watchdog {
    /// Máy báo "đang đo" mà quá thời gian này chưa báo "đo xong" -> coi là treo (bình thường ~2,6 s)
    pub busy_timeout: Duration,
    /// Không có sự kiện nào trong khoảng này -> gửi lệnh vô hại 4 để kiểm tra máy còn trả lời không
    pub heartbeat: Duration,
    /// Nghỉ giữa lúc giải phóng DLL và khởi tạo lại
    pub reconnect_pause: Duration,
}

impl Default for Watchdog {
    fn default() -> Self {
        Self { busy_timeout: Duration::from_secs(20), heartbeat: Duration::from_secs(60), reconnect_pause: Duration::from_secs(3) }
    }
}

/// Kết quả một lần chờ sự kiện
#[derive(Debug, Clone, Default)]
pub struct WaitResult {
    pub ev_type: i32,
    pub ident: String,
    pub code: i32,
    /// Dữ liệu kèm sự kiện (vd kết quả đo dạng XML gửi kèm sự kiện "đo xong"); rỗng nếu không có
    pub data: String,
}

pub trait ByKApi: Send + Sync {
    fn enable_tcpip(&self);
    fn set_ip_range(&self, ip: [u8; 4]);
    fn init(&self, name: &str, key: &str) -> i32;
    fn de_init(&self);
    fn register_event(&self, id: i32);
    fn list_all(&self) -> Result<String, i32>;
    fn init_connection(&self, ident: &str) -> i32;
    fn deinit_connection(&self, ident: &str) -> i32;
    fn send_receive(&self, ident: &str, xml: &str) -> Result<String, i32>;
    /// Chặn cho tới khi có sự kiện (hoặc bị cancel_wait)
    fn wait_event(&self) -> WaitResult;
    fn cancel_wait(&self);
}

// ---------------------------------------------------------------------------------------------
//  XML
// ---------------------------------------------------------------------------------------------
pub fn command_xml(cmd: i32, params: &str) -> String {
    format!("<?xml version=\"1.0\" encoding=\"utf-8\"?><Command Id=\"{cmd}\">{params}</Command>")
}

/// Phân loại câu trả lời của máy.
#[derive(Debug, PartialEq)]
pub enum Reply {
    /// Đúng câu trả lời cho lệnh vừa gửi (hoặc không ghi Id)
    Ok,
    /// Máy báo lỗi (mã, nội dung). Mã 510 = hết thời gian chờ, máy không trả lời kịp
    Error(String, String),
    /// Câu trả lời của một lệnh KHÁC (thường là lệnh trước đó bị hết giờ, nay mới về) -> lệch nhịp
    Stale(i32),
}

pub const ERR_TIMEOUT: &str = "510";

pub fn classify_reply(xml: &str, cmd: i32) -> Reply {
    let Ok(doc) = roxmltree::Document::parse(xml.trim_start_matches('\u{feff}').trim()) else { return Reply::Ok };
    if let Some(e) = doc.descendants().find(|n| n.has_tag_name("Error")) {
        let text = e.text().unwrap_or("").trim().to_string();
        return Reply::Error(e.attribute("Code").unwrap_or("").to_string(), if text.is_empty() { e.attribute("Text").unwrap_or("").to_string() } else { text });
    }
    match doc.descendants().find(|n| n.has_tag_name("CommandResult")).and_then(|n| n.attribute("Id")).and_then(|x| x.trim().parse::<i32>().ok()) {
        Some(id) if id != cmd => Reply::Stale(id),
        _ => Reply::Ok,
    }
}

const START_ONLINE_PARAMS: &str = "<Parameters><ParameterBool Name=\"Transmission\" Value=\"true\" />\
<ParameterBool Name=\"Haze\" Value=\"true\" /><ParameterBool Name=\"Clarity\" Value=\"false\" />\
<ParameterBool Name=\"Continuous\" Value=\"false\" /><ParameterInt32 Name=\"Continuous_Delay\" Value=\"0\" /></Parameters>";

#[derive(Debug, PartialEq)]
pub struct Measure {
    pub t: Option<f64>,
    pub h: Option<f64>,
    pub timestamp: Option<String>,
    /// Mã định danh lần đo (thuộc tính Guid) – dùng để không ghi trùng 1 lần đo
    pub guid: Option<String>,
}

/// Kết quả lệnh 403; Err nếu máy báo lỗi hoặc XML hỏng.
pub fn parse_measure(xml: &str) -> Result<Measure, String> {
    let doc = roxmltree::Document::parse(xml.trim_start_matches('\u{feff}').trim()).map_err(|e| format!("XML lỗi: {e}"))?;
    if let Some(err) = doc.descendants().find(|n| n.has_tag_name("Error")) {
        let t = err.text().unwrap_or("").trim();
        return Err(format!("Máy báo lỗi: {}", if t.is_empty() { err.attribute("Text").unwrap_or("?") } else { t }));
    }
    let (mut t, mut h) = (None, None);
    for sv in doc.descendants().filter(|n| n.has_tag_name("ScaleValue")) {
        let (Some(id), Some(v)) = (sv.attribute("Id"), sv.attribute("Value")) else { continue };
        let (Ok(id), Ok(v)) = (id.trim().parse::<i64>(), v.trim().replace(',', ".").parse::<f64>()) else { continue };
        match id {
            SCALE_TRANSMISSION_C => t = Some(v),
            SCALE_HAZE_C => h = Some(v),
            _ => {}
        }
    }
    let mv = doc.descendants().find(|n| n.has_tag_name("MeasureValue"));
    let timestamp = mv.and_then(|n| n.attribute("TimeStamp")).map(String::from);
    let guid = mv.and_then(|n| n.attribute("Guid")).map(String::from);
    Ok(Measure { t, h, timestamp, guid })
}

pub fn parse_serial(xml: &str) -> String {
    roxmltree::Document::parse(xml.trim_start_matches('\u{feff}').trim())
        .ok()
        .and_then(|d| d.descendants().find(|n| n.attribute("Name") == Some("SerialNumber")).and_then(|n| n.attribute("Value").map(String::from)))
        .unwrap_or_default()
}

pub fn parse_identifiers(xml: &str) -> Vec<String> {
    roxmltree::Document::parse(xml.trim_start_matches('\u{feff}').trim())
        .map(|d| d.descendants().filter_map(|n| n.attribute("Identifier").map(String::from)).collect())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------------------------
//  Luồng máy i
// ---------------------------------------------------------------------------------------------
pub struct InstrumentI {
    stop: Arc<AtomicBool>,
    /// đóng kiểu phần mềm cũ: 401 rồi thoát, không giải phóng DLL
    exiting: Arc<AtomicBool>,
    online: Arc<AtomicBool>,
    /// để đánh thức luồng phiên khi dừng
    wake: Sender<WaitResult>,
    handle: Option<JoinHandle<()>>,
}

/// Mã đánh thức nội bộ (không phải sự kiện của DLL)
const WAKE: i32 = -1;
const CAL_START: i32 = -2;
const CAL_END: i32 = -3;

impl InstrumentI {
    pub fn start(api: Arc<dyn ByKApi>, events: Sender<Event>, raw_log: PathBuf, ip: String, repaint: impl Fn() + Send + 'static) -> Self {
        Self::start_with(api, events, raw_log, ip, repaint, Watchdog::default())
    }

    pub fn start_with(
        api: Arc<dyn ByKApi>,
        events: Sender<Event>,
        raw_log: PathBuf,
        ip: String,
        repaint: impl Fn() + Send + 'static,
        wd: Watchdog,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let exiting = Arc::new(AtomicBool::new(false));
        let online = Arc::new(AtomicBool::new(false));
        let (wake, ev_rx) = std::sync::mpsc::channel();
        let (s2, e2, o2, w2) = (stop.clone(), exiting.clone(), online.clone(), wake.clone());
        let handle = std::thread::spawn(move || {
            let mut sess = Session {
                api,
                tx: events,
                stop: s2,
                exiting: e2,
                online: o2,
                raw: Mutex::new(std::fs::OpenOptions::new().create(true).append(true).open(raw_log).ok()),
                ident: None,
                serial: String::new(),
                last_guid: None,
                repaint: Box::new(repaint),
                wd,
                ev_tx: w2,
                ev_rx,
                reader: None,
                last_status: 0,
                busy_since: None,
                last_event: Instant::now(),
            };
            sess.run(&ip);
        });
        Self { stop, exiting, online, wake, handle: Some(handle) }
    }

    /// Nạp BYKCommunication.dll thật cạnh chương trình rồi chạy. Lỗi -> gửi Event::Error.
    pub fn start_dll(app_dir: &Path, events: Sender<Event>, raw_log: PathBuf, ip: String, repaint: impl Fn() + Send + 'static) -> Option<Self> {
        match dll::DllApi::load(app_dir) {
            Ok(api) => Some(Self::start(Arc::new(api), events, raw_log, ip, repaint)),
            Err(e) => {
                let _ = events.send(Event::Error(e));
                repaint();
                None
            }
        }
    }

    fn finish(&mut self, exiting: bool) {
        if let Some(h) = self.handle.take() {
            self.exiting.store(exiting, Ordering::Relaxed);
            self.stop.store(true, Ordering::Relaxed);
            let _ = self.wake.send(WaitResult { ev_type: WAKE, ..Default::default() });
            let _ = h.join();
        }
    }
}

impl Device for InstrumentI {
    fn is_online(&self) -> bool {
        self.online.load(Ordering::Relaxed)
    }
    fn operate(&self) {}
    fn stop(&mut self) {
        self.finish(false);
    }
    fn close_for_exit(&mut self) {
        self.finish(true);
    }
    fn set_calibration(&mut self, on: bool) -> bool {
        let _ = self.wake.send(WaitResult { ev_type: if on { CAL_START } else { CAL_END }, ..Default::default() });
        true
    }
}

impl Drop for InstrumentI {
    fn drop(&mut self) {
        self.finish(false);
    }
}

/// Luồng đọc sự kiện: chỉ gọi waitForEventDataEx rồi chuyển sự kiện sang luồng phiên.
/// Giống phần mềm cũ của NSG: luồng này chạy song song, lệnh được gửi từ luồng khác.
struct Reader {
    quit: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

struct Session {
    api: Arc<dyn ByKApi>,
    tx: Sender<Event>,
    stop: Arc<AtomicBool>,
    exiting: Arc<AtomicBool>,
    online: Arc<AtomicBool>,
    raw: Mutex<Option<std::fs::File>>,
    ident: Option<String>,
    serial: String,
    /// Guid của lần đo vừa ghi (chống ghi trùng)
    last_guid: Option<String>,
    repaint: Box<dyn Fn() + Send>,
    wd: Watchdog,
    ev_tx: Sender<WaitResult>,
    ev_rx: std::sync::mpsc::Receiver<WaitResult>,
    reader: Option<Reader>,
    /// trạng thái máy báo gần nhất (0 = chưa có)
    last_status: i32,
    busy_since: Option<Instant>,
    last_event: Instant,
}

/// Pha chờ giữa lệnh 4 và lệnh bật Online. Phần mềm cũ bật Online bằng Timer (100 ms) trên luồng giao diện.
#[cfg(not(test))]
const START_DELAY: Duration = Duration::from_millis(300);
#[cfg(test)]
const START_DELAY: Duration = Duration::from_millis(1);

impl Session {
    fn log(&self, s: &str) {
        use std::io::Write;
        if let Ok(mut g) = self.raw.lock() {
            if let Some(f) = g.as_mut() {
                // thêm mốc thời gian (có mili giây) để biết trình tự và độ trễ giữa các sự kiện
                let _ = writeln!(f, "[{}] {s}", chrono::Local::now().format("%H:%M:%S%.3f"));
            }
        }
    }

    fn send(&self, ev: Event) {
        let _ = self.tx.send(ev);
        (self.repaint)();
    }

    /// Gửi 1 lệnh, trả về câu trả lời thô (không kiểm tra nội dung).
    fn send_raw(&self, ident: &str, cmd: i32, params: &str) -> Result<String, String> {
        let xml = command_xml(cmd, params);
        self.log(&format!(">> {xml}"));
        match self.api.send_receive(ident, &xml) {
            Ok(r) => {
                self.log(&format!("<< {r}"));
                Ok(r)
            }
            Err(rc) => {
                self.log(&format!("<< (lỗi DLL {rc})"));
                Err(format!("BykCommunicationDLL Error: {rc}"))
            }
        }
    }

    /// Gửi lệnh và KIỂM TRA câu trả lời. Máy hết giờ (510) hoặc trả lời lệch nhịp (câu trả lời của lệnh cũ)
    /// -> đồng bộ lại rồi gửi lại 1 lần. Lỗi khác -> Err.
    fn command(&self, ident: &str, cmd: i32, params: &str) -> Result<String, String> {
        let mut last = String::new();
        for attempt in 0..2 {
            let r = self.send_raw(ident, cmd, params)?;
            match classify_reply(&r, cmd) {
                Reply::Ok => return Ok(r),
                Reply::Error(code, text) if code != ERR_TIMEOUT => return Err(format!("Máy báo lỗi {code}: {text}")),
                Reply::Error(code, text) => last = format!("máy không trả lời kịp (lỗi {code}: {text})"),
                Reply::Stale(id) => last = format!("nhận nhầm câu trả lời của lệnh {id} (lệch nhịp)"),
            }
            self.log(&format!("lệnh {cmd}: {last}"));
            if attempt == 0 && !self.stop.load(Ordering::Relaxed) {
                std::thread::sleep(RETRY_PAUSE);
                self.resync(ident);
            }
        }
        Err(format!("Lệnh {cmd}: {last}"))
    }

    /// Xả các câu trả lời trễ còn tồn: gửi lệnh vô hại 4 (đọc thông tin máy) cho tới khi nhận đúng câu trả lời của nó.
    fn resync(&self, ident: &str) -> bool {
        for _ in 0..4 {
            if self.stop.load(Ordering::Relaxed) {
                return false;
            }
            if let Ok(r) = self.send_raw(ident, CMD_DEVICE_INFO, "") {
                if classify_reply(&r, CMD_DEVICE_INFO) == Reply::Ok {
                    self.log("đồng bộ lại với máy: OK");
                    return true;
                }
            }
            std::thread::sleep(RETRY_PAUSE);
        }
        self.log("đồng bộ lại với máy: KHÔNG được");
        false
    }

    fn set_online(&mut self, on: bool) {
        self.online.store(on, Ordering::Relaxed);
        self.busy_since = None;
        self.last_event = Instant::now();
    }

    fn start_reader(&mut self) {
        let quit = Arc::new(AtomicBool::new(false));
        let (q, api, tx) = (quit.clone(), self.api.clone(), self.ev_tx.clone());
        let handle = std::thread::spawn(move || {
            loop {
                let w = api.wait_event();
                if q.load(Ordering::Relaxed) || tx.send(w).is_err() {
                    break;
                }
            }
        });
        self.reader = Some(Reader { quit, handle });
    }

    /// Dừng luồng đọc (chỉ dùng khi kết nối lại trong cùng chương trình)
    fn stop_reader(&mut self) {
        if let Some(r) = self.reader.take() {
            r.quit.store(true, Ordering::Relaxed);
            self.api.cancel_wait();
            let _ = r.handle.join();
        }
        while self.ev_rx.try_recv().is_ok() {}
    }

    /// Khởi tạo DLL và kết nối máy, theo đúng thứ tự phần mềm cũ:
    /// init -> đăng ký sự kiện -> chạy luồng đọc sự kiện -> liệt kê máy -> initConnection + lệnh 4 -> chờ -> lệnh 400.
    fn connect(&mut self) -> bool {
        if self.api.init(INIT_NAME, INIT_KEY) != 0 {
            return false;
        }
        for id in EVENT_IDS {
            self.api.register_event(id);
        }
        self.start_reader();
        match self.api.list_all() {
            Ok(text) => {
                self.log(&format!("listAllInstruments: {text}"));
                for id in parse_identifiers(&text) {
                    self.add(&id);
                }
            }
            Err(rc) => self.log(&format!("listAllInstruments lỗi {rc}")),
        }
        true
    }

    /// Giải phóng hẳn DLL (để kết nối lại trong cùng chương trình)
    fn release(&mut self) {
        self.stop_reader();
        if let Some(id) = self.ident.take() {
            self.api.deinit_connection(&id);
        }
        self.set_online(false);
        self.api.de_init();
    }

    /// Phần mềm cũ chỉ gửi 401 khi máy đang ở trạng thái port/đo xong (không gửi lúc đang đo).
    fn stop_online_allowed(&self) -> bool {
        matches!(self.last_status, ST_PORT_CLARITY | ST_PORT_HAZE | ST_NO_PORT | ST_MEASURE_END)
    }

    /// Tắt Online như phần mềm cũ: nếu đang đo thì chờ đo xong (tối đa 5 s), rồi gửi 401 một lần.
    fn stop_online_like_old(&mut self) {
        if !self.online.load(Ordering::Relaxed) {
            return;
        }
        let end = Instant::now() + Duration::from_secs(5);
        while self.last_status == ST_BUSY && Instant::now() < end {
            if let Ok(w) = self.ev_rx.recv_timeout(Duration::from_millis(200)) {
                self.handle_event(w);
            }
        }
        if let (true, Some(id)) = (self.stop_online_allowed(), self.ident.clone()) {
            let _ = self.send_raw(&id, CMD_STOP_ONLINE, "");
        } else {
            self.log(&format!("không gửi 401 (trạng thái máy {}), giống phần mềm cũ", self.last_status));
        }
    }

    /// Người dùng bấm "Calibration": tắt Online để mở khoá bàn phím máy, GIỮ kết nối DLL
    /// (không đóng chương trình -> không phải giải phóng/khởi tạo lại DLL mỗi 2 giờ).
    fn calibration_start(&mut self) {
        self.log("người dùng: calibration -> tắt Online");
        let end = Instant::now() + Duration::from_secs(5);
        while self.last_status == ST_BUSY && Instant::now() < end {
            if let Ok(w) = self.ev_rx.recv_timeout(Duration::from_millis(200)) {
                self.handle_event(w);
            }
        }
        if let (true, Some(id)) = (self.online.load(Ordering::Relaxed), self.ident.clone()) {
            if let Err(e) = self.command(&id, CMD_STOP_ONLINE, "") {
                self.log(&format!("tắt Online lỗi: {e}"));
            }
        }
        self.set_online(false);
        self.send(Event::Paused("Đã tắt Online: tiến hành calibration trên máy. Calibration xong và máy về màn hình chính thì bấm \"Xong calibration\".".into()));
    }

    /// Người dùng bấm "Xong calibration": bật lại Online.
    fn calibration_end(&mut self) {
        let Some(id) = self.ident.clone() else {
            self.reconnect("chưa có máy sau calibration");
            return;
        };
        self.log("người dùng: xong calibration -> bật Online");
        std::thread::sleep(START_DELAY);
        self.last_status = 0;
        match self.command(&id, CMD_START_ONLINE, START_ONLINE_PARAMS) {
            Ok(_) => {
                self.set_online(true);
                self.send(Event::ConnectedI { serial: self.serial.clone(), identifier: id });
            }
            Err(e) => self.reconnect(&format!("không bật lại được Online: {e}")),
        }
    }

    /// Giống đóng rồi mở lại chương trình: tắt Online, giải phóng DLL, khởi tạo lại, kết nối lại.
    fn reconnect(&mut self, why: &str) {
        self.log(&format!("!! máy i không phản hồi ({why}) -> tự kết nối lại"));
        self.send(Event::Error(format!(
            "Máy i không phản hồi ({why}). Đang tự kết nối lại... Lần đo đang dở (nếu có) cần đo lại."
        )));
        if let Some(id) = self.ident.clone() {
            // gửi 1 lần, không thử lại: máy đang treo thì lệnh nào cũng hết giờ
            let _ = self.send_raw(&id, CMD_STOP_ONLINE, "");
        }
        self.release();
        let mut n = 0u32;
        while !self.stop.load(Ordering::Relaxed) {
            std::thread::sleep(self.wd.reconnect_pause);
            if self.stop.load(Ordering::Relaxed) {
                return;
            }
            n += 1;
            if n <= 3 || n % 20 == 0 {
                self.log(&format!("kết nối lại lần {n}"));
            }
            if self.connect() && self.ident.is_some() && self.online.load(Ordering::Relaxed) {
                return;
            }
            self.release();
            if n == 3 {
                self.send(Event::Error(
                    "Chưa kết nối lại được máy i. Tắt rồi bật lại máy haze-gard i (hoặc rút/cắm lại cáp USB); \
                     chương trình sẽ tự kết nối khi máy sẵn sàng."
                        .into(),
                ));
            }
        }
    }

    /// Máy còn trả lời không? Gửi lệnh vô hại 4, tối đa 2 lần.
    fn heartbeat(&self) -> bool {
        let Some(id) = self.ident.clone() else { return true };
        for _ in 0..2 {
            if let Ok(r) = self.send_raw(&id, CMD_DEVICE_INFO, "") {
                if classify_reply(&r, CMD_DEVICE_INFO) == Reply::Ok {
                    return true;
                }
            }
        }
        false
    }

    fn run(&mut self, ip: &str) {
        self.log(&format!("=== Haze Gard {} – bắt đầu kết nối máy i ===", env!("CARGO_PKG_VERSION")));
        self.api.enable_tcpip();
        let ip = ip.trim();
        if !ip.is_empty() {
            let parts: Vec<u8> = ip.split('.').filter_map(|x| x.parse().ok()).collect();
            if parts.len() == 4 {
                self.api.set_ip_range([parts[0], parts[1], parts[2], parts[3]]);
            }
        }
        if !self.connect() {
            self.log("init DLL lỗi: DLL đang được chương trình khác dùng");
            self.send(Event::Error(
                "BykCommunication.dll đang được chương trình khác dùng: đóng Client_HazeGard.exe hoặc cửa sổ Haze Gard \
                 đang mở khác rồi thử lại."
                    .into(),
            ));
            return;
        }
        let tick = (self.wd.busy_timeout.min(self.wd.heartbeat) / 10).clamp(Duration::from_millis(20), Duration::from_secs(1));
        while !self.stop.load(Ordering::Relaxed) {
            match self.ev_rx.recv_timeout(tick) {
                Ok(w) if w.ev_type == WAKE => continue,
                Ok(w) if w.ev_type == CAL_START => {
                    self.calibration_start();
                    continue;
                }
                Ok(w) if w.ev_type == CAL_END => {
                    self.calibration_end();
                    continue;
                }
                Ok(w) => self.handle_event(w),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(_) => break,
            }
            if self.stop.load(Ordering::Relaxed) || !self.online.load(Ordering::Relaxed) {
                continue;
            }
            if self.busy_since.is_some_and(|t| t.elapsed() > self.wd.busy_timeout) {
                self.reconnect("máy báo đang đo nhưng không báo đo xong");
            } else if self.last_event.elapsed() > self.wd.heartbeat {
                self.log("kiểm tra máy (không có sự kiện một lúc)");
                if self.heartbeat() {
                    self.last_event = Instant::now();
                } else {
                    self.reconnect("không trả lời lệnh kiểm tra");
                }
            }
        }
        if self.exiting.load(Ordering::Relaxed) {
            // Thoát chương trình: làm như phần mềm cũ của NSG — chỉ tắt Online, KHÔNG hủy chờ sự kiện,
            // KHÔNG giải phóng DLL; hệ điều hành dọn khi tiến trình kết thúc.
            self.stop_online_like_old();
            self.log("đóng chương trình");
        } else {
            self.stop_online_like_old();
            self.release();
        }
    }

    fn handle_event(&mut self, w: WaitResult) {
        self.log(&format!("EVENT type={} ident={} code={} data({})={}", w.ev_type, w.ident, w.code, w.data.len(), w.data));
        if w.ev_type != 0 {
            self.last_event = Instant::now();
        }
        match w.ev_type {
            EV_ADD => self.add(&w.ident),
            EV_REMOVE => {
                if self.ident.as_deref() == Some(w.ident.as_str()) {
                    // phần mềm cũ: deinitConnection khi máy bị rút
                    self.api.deinit_connection(&w.ident);
                    self.set_online(false);
                    self.ident = None;
                    self.send(Event::Error("Máy i bị rút / mất kết nối.".into()));
                }
            }
            EV_STATUS if self.ident.as_deref() == Some(w.ident.as_str()) => self.status(w.code, &w.data),
            _ => {}
        }
    }

    fn add(&mut self, ident: &str) {
        if self.ident.is_some() {
            return; // chỉ dùng máy đầu tiên
        }
        self.api.init_connection(ident);
        let serial = self.command(ident, CMD_DEVICE_INFO, "").map(|x| parse_serial(&x)).unwrap_or_default();
        self.ident = Some(ident.to_string());
        self.last_status = 0;
        std::thread::sleep(START_DELAY);
        if let Err(e) = self.command(ident, CMD_START_ONLINE, START_ONLINE_PARAMS) {
            // Lần trước tắt chương trình có thể máy chưa kịp thoát Online (lệnh 401 hết giờ):
            // tắt Online rồi bật lại 1 lần.
            self.log(&format!("bật Online lỗi: {e} -> thử tắt Online (401) rồi bật lại"));
            let _ = self.command(ident, CMD_STOP_ONLINE, "");
            if let Err(e2) = self.command(ident, CMD_START_ONLINE, START_ONLINE_PARAMS) {
                self.send(Event::Error(format!(
                    "Máy i không phản hồi lệnh bật Online ({e2}).\nTắt rồi bật lại máy haze-gard i (hoặc rút/cắm lại cáp USB), \
                     sau đó mở lại chương trình. Kết quả đo lúc này có thể không đúng."
                )));
                return;
            }
        }
        self.set_online(true);
        self.serial = serial.clone();
        self.send(Event::ConnectedI { serial, identifier: ident.to_string() });
    }

    fn status(&mut self, code: i32, data: &str) {
        self.last_status = code;
        if code == ST_BUSY {
            self.busy_since.get_or_insert_with(Instant::now);
        } else if code == ST_MEASURE_END || code == ST_ONLINE_END {
            self.busy_since = None;
        }
        match code {
            ST_MEASURE_END => {
                // Giống phần mềm cũ (InstrumentHazeGard.InstrumentStatus): nếu sự kiện "đo xong" đã kèm
                // kết quả thì dùng luôn; không kèm (thực tế luôn vậy) thì đọc bằng lệnh 403.
                let data = data.trim_matches(char::from(0)).trim();
                let res = if !data.is_empty() {
                    parse_measure(data)
                } else {
                    let id = self.ident.clone().unwrap_or_default();
                    self.command(&id, CMD_READ_ONLINE, "").and_then(|x| parse_measure(&x))
                };
                match res {
                    Ok(m) => {
                        if m.guid.is_some() && m.guid == self.last_guid {
                            self.log(&format!("bỏ qua kết quả trùng (Guid {})", m.guid.as_deref().unwrap_or("")));
                            return;
                        }
                        self.last_guid = m.guid.clone();
                        self.send(Event::Result { t: m.t, h: m.h })
                    }
                    Err(e) => self.send(Event::Error(format!("Đọc kết quả lỗi: {e}"))),
                }
            }
            ST_ONLINE_END => {
                // Máy tự ra khỏi Online (thường do người đứng máy vào menu calibration trên máy).
                // KHÔNG tự bật lại (sẽ khoá bàn phím giữa lúc calibration) — chờ người dùng bấm "Xong calibration".
                self.set_online(false);
                self.send(Event::Paused(
                    "Máy i đã thoát chế độ Online (calibration / thao tác trên máy). Xong thì bấm \"Xong calibration\" để đo tiếp.".into(),
                ));
            }
            ST_PORT_CLARITY => self.send(Event::PortSwitch),
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------------------------
//  DLL thật (libloading). Hàm export dạng stdcall decorated: _ten@N
// ---------------------------------------------------------------------------------------------
pub mod dll {
    use super::*;
    use libloading::Library;
    use std::ffi::{CString, c_char};

    type FInit = unsafe extern "system" fn(*const c_char, *const c_char) -> i32;
    type FVoid = unsafe extern "system" fn();
    type FDeInit = unsafe extern "system" fn() -> i32;
    type FRegister = unsafe extern "system" fn(i32) -> i32;
    type FList = unsafe extern "system" fn(*mut u8, u32, *mut i32) -> i32;
    type FConn = unsafe extern "system" fn(*const c_char) -> i32;
    type FDeConn = unsafe extern "system" fn(*const c_char) -> i32;
    type FSendRecv = unsafe extern "system" fn(*const c_char, *const c_char, u32, *mut u8, u32, *mut i32) -> i32;
    type FWait = unsafe extern "system" fn(i32, *mut i32, *mut u8, u32, *mut i32, *mut u8, u32, *mut i32) -> i32;
    type FIpRange = unsafe extern "system" fn(*const u8);

    pub struct DllApi {
        _lib: Library,
        init: FInit,
        de_init: FDeInit,
        enable_tcpip: FVoid,
        set_ip: FIpRange,
        register: FRegister,
        list: FList,
        init_conn: FConn,
        deinit_conn: FDeConn,
        send_recv: FSendRecv,
        wait: FWait,
        cancel: FVoid,
    }

    // con trỏ hàm + Library đều dùng được giữa các luồng; DLL tự khoá nội bộ (phần mềm gốc cũng gọi từ nhiều luồng)
    unsafe impl Send for DllApi {}
    unsafe impl Sync for DllApi {}

    impl DllApi {
        #[allow(unreachable_code)]
        pub fn load(app_dir: &Path) -> Result<Self, String> {
            #[cfg(all(windows, target_pointer_width = "64"))]
            return Err("Máy i cần bản chương trình 32-bit (BYKCommunication.dll là bản 32-bit). Build với target i686-pc-windows-msvc.".into());
            #[allow(unreachable_code)]
            {
                // ưu tiên file cạnh exe; không có -> dùng bản nhúng trong exe (nếu build với --features embed_dll)
                let beside = [app_dir.join("BYKCommunication.dll"), PathBuf::from("BYKCommunication.dll")].into_iter().find(|p| p.exists());
                let path = match beside {
                    Some(p) => p,
                    None => extract_embedded()?,
                };
                Self::load_path(&path, true)
            }
        }

        /// `decorated` = tên export stdcall `_ten@N` (DLL thật); false = tên trơn (chỉ để test bằng thư viện giả trên Linux)
        pub fn load_path(path: &Path, decorated: bool) -> Result<Self, String> {
            unsafe {
                let lib = Library::new(path).map_err(|e| format!("Không nạp được {}: {e}", path.display()))?;
                macro_rules! sym {
                    ($base:expr, $n:expr, $t:ty) => {{
                        let name = if decorated { format!("_{}@{}", $base, $n) } else { $base.to_string() };
                        *lib.get::<$t>(name.as_bytes()).map_err(|e| format!("Thiếu hàm {name} trong DLL: {e}"))?
                    }};
                }
                Ok(Self {
                    init: sym!("init", 8, FInit),
                    de_init: sym!("deInit", 0, FDeInit),
                    enable_tcpip: sym!("enableTCPIPConnections", 0, FVoid),
                    set_ip: sym!("setIPAddressRange", 4, FIpRange),
                    register: sym!("registerEventMessage", 4, FRegister),
                    list: sym!("listAllInstruments", 12, FList),
                    init_conn: sym!("initConnection", 4, FConn),
                    deinit_conn: sym!("deinitConnection", 4, FDeConn),
                    send_recv: sym!("SendReceive", 24, FSendRecv),
                    wait: sym!("waitForEventDataEx", 32, FWait),
                    cancel: sym!("cancelWaitForEvent", 0, FVoid),
                    _lib: lib,
                })
            }
        }
    }

    #[cfg(feature = "embed_dll")]
    static EMBEDDED: &[u8] = include_bytes!("../assets/BYKCommunication.dll");

    /// Giải nén DLL nhúng ra %TEMP%\\HazeGardLogger\\<mã băm>\\ rồi trả đường dẫn.
    fn extract_embedded() -> Result<PathBuf, String> {
        #[cfg(feature = "embed_dll")]
        {
            use sha2::{Digest, Sha256};
            let h: String = Sha256::digest(EMBEDDED).iter().take(6).map(|b| format!("{b:02x}")).collect();
            let dir = std::env::temp_dir().join("HazeGardLogger").join(h);
            std::fs::create_dir_all(&dir).map_err(|e| format!("Không tạo được thư mục tạm: {e}"))?;
            let p = dir.join("BYKCommunication.dll");
            if std::fs::metadata(&p).map(|m| m.len() as usize).ok() != Some(EMBEDDED.len()) {
                std::fs::write(&p, EMBEDDED).map_err(|e| format!("Không giải nén được DLL nhúng: {e}"))?;
            }
            Ok(p)
        }
        #[cfg(not(feature = "embed_dll"))]
        Err("Không thấy BYKCommunication.dll cạnh chương trình.".into())
    }

    fn cstr(s: &str) -> CString {
        CString::new(s.replace('\0', "")).unwrap_or_default()
    }

    fn cut(buf: &[u8], n: i32) -> String {
        let n = (n.max(0) as usize).min(buf.len());
        String::from_utf8_lossy(&buf[..n]).into_owned()
    }

    impl ByKApi for DllApi {
        fn enable_tcpip(&self) {
            unsafe { (self.enable_tcpip)() }
        }
        fn set_ip_range(&self, ip: [u8; 4]) {
            unsafe { (self.set_ip)(ip.as_ptr()) }
        }
        fn init(&self, name: &str, key: &str) -> i32 {
            let (n, k) = (cstr(name), cstr(key));
            unsafe { (self.init)(n.as_ptr(), k.as_ptr()) }
        }
        fn de_init(&self) {
            unsafe {
                (self.de_init)();
            }
        }
        fn register_event(&self, id: i32) {
            unsafe {
                (self.register)(id);
            }
        }
        fn list_all(&self) -> Result<String, i32> {
            let mut buf = vec![0u8; BUF];
            let mut n: i32 = 0;
            let rc = unsafe { (self.list)(buf.as_mut_ptr(), BUF as u32, &mut n) };
            let _ = rc; // phần mềm gốc bỏ qua mã trả về của hàm này
            Ok(cut(&buf, n))
        }
        fn init_connection(&self, ident: &str) -> i32 {
            let i = cstr(ident);
            unsafe { (self.init_conn)(i.as_ptr()) }
        }
        fn deinit_connection(&self, ident: &str) -> i32 {
            let i = cstr(ident);
            unsafe { (self.deinit_conn)(i.as_ptr()) }
        }
        fn send_receive(&self, ident: &str, xml: &str) -> Result<String, i32> {
            let (i, x) = (cstr(ident), cstr(xml));
            let mut buf = vec![0u8; BUF];
            let mut n: i32 = 0;
            let rc = unsafe { (self.send_recv)(i.as_ptr(), x.as_ptr(), xml.len() as u32, buf.as_mut_ptr(), BUF as u32, &mut n) };
            if rc != 0 { Err(rc) } else { Ok(cut(&buf, n)) }
        }
        fn wait_event(&self) -> WaitResult {
            let (mut ev, mut code, mut dlen) = (0i32, 0i32, 0i32);
            let mut ident = [0u8; 60];
            let mut data = vec![0u8; 5125];
            unsafe { (self.wait)(7, &mut ev, ident.as_mut_ptr(), 60, &mut code, data.as_mut_ptr(), 5125, &mut dlen) };
            let end = ident.iter().position(|&b| b == 0).unwrap_or(ident.len());
            WaitResult { ev_type: ev, ident: String::from_utf8_lossy(&ident[..end]).into_owned(), code, data: cut(&data, dlen) }
        }
        fn cancel_wait(&self) {
            unsafe { (self.cancel)() }
        }
    }
}

// ---------------------------------------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;

    const MEAS2: &str = r#"<CommandResult><Data><MeasureValue Guid="y" TimeStamp="2026-11-11T10:01:00"><ScaleValue Id="500" Value="84.5"/><ScaleValue Id="501" Value="1.60"/></MeasureValue></Data></CommandResult>"#;
    const MEAS: &str = r#"<CommandResult><Data><MeasureValue Guid="x" TimeStamp="2026-11-11T10:00:00"><ScaleValue Id="500" Value="85.0"/><ScaleValue Id="501" Value="1.57"/><ScaleValue Id="506" Value="99.1"/></MeasureValue></Data></CommandResult>"#;
    const INFO: &str = r#"<CommandResult><Data><DataValueCollection><DataValue Name="Foo" Value="1"/><DataValue Name="SerialNumber" Value="2088061"/></DataValueCollection></Data></CommandResult>"#;

    #[test]
    fn xml_parsing() {
        let m = parse_measure(MEAS).unwrap();
        assert_eq!((m.t, m.h, m.timestamp.as_deref()), (Some(85.0), Some(1.57), Some("2026-11-11T10:00:00")));
        assert!(parse_measure(r#"<CommandResult><Error>No sample</Error></CommandResult>"#).unwrap_err().contains("No sample"));
        assert_eq!(parse_serial(INFO), "2088061");
        assert_eq!(parse_identifiers(r#"<Instruments><Instrument Identifier="USB0"/><Instrument Identifier="USB1"/></Instruments>"#), vec!["USB0", "USB1"]);
        assert_eq!(command_xml(401, ""), "<?xml version=\"1.0\" encoding=\"utf-8\"?><Command Id=\"401\"></Command>");
    }

    /// Máy giả: ghi lại lệnh, bắn 1 sự kiện "đo xong", rồi chờ cancel.
    struct Fake {
        sent: Mutex<Vec<String>>,
        /// các sự kiện "đo xong" sẽ phát lần lượt: dữ liệu kèm theo ("" = không kèm)
        script: Mutex<Vec<&'static str>>,
        cancel: (Mutex<bool>, Condvar),
    }
    impl Fake {
        fn new(script: Vec<&'static str>) -> Arc<Self> {
            Arc::new(Self { sent: Mutex::new(vec![]), script: Mutex::new(script), cancel: (Mutex::new(false), Condvar::new()) })
        }
    }
    impl ByKApi for Fake {
        fn enable_tcpip(&self) {}
        fn set_ip_range(&self, _ip: [u8; 4]) {}
        fn init(&self, name: &str, key: &str) -> i32 {
            self.sent.lock().unwrap().push(format!("init {name} {key}"));
            0
        }
        fn de_init(&self) {
            self.sent.lock().unwrap().push("deinit".into());
        }
        fn register_event(&self, _id: i32) {}
        fn list_all(&self) -> Result<String, i32> {
            Ok(r#"<Instruments><Instrument Identifier="USB0"/></Instruments>"#.into())
        }
        fn init_connection(&self, _i: &str) -> i32 {
            0
        }
        fn deinit_connection(&self, _i: &str) -> i32 {
            0
        }
        fn send_receive(&self, _i: &str, xml: &str) -> Result<String, i32> {
            self.sent.lock().unwrap().push(xml.to_string());
            let id = xml.split("Id=\"").nth(1).unwrap().split('"').next().unwrap();
            Ok(match id {
                "4" => INFO,
                "403" => MEAS2,
                _ => "<CommandResult/>",
            }
            .to_string())
        }
        fn wait_event(&self) -> WaitResult {
            let mut sc = self.script.lock().unwrap();
            if !sc.is_empty() {
                let data = sc.remove(0);
                std::thread::sleep(Duration::from_millis(50));
                return WaitResult { ev_type: EV_STATUS, ident: "USB0".into(), code: ST_MEASURE_END, data: data.into() };
            }
            drop(sc);
            let (m, c) = &self.cancel;
            let mut g = m.lock().unwrap();
            while !*g {
                g = c.wait_timeout(g, Duration::from_secs(5)).unwrap().0;
            }
            WaitResult::default()
        }
        fn cancel_wait(&self) {
            *self.cancel.0.lock().unwrap() = true;
            self.cancel.1.notify_all();
        }
    }

    fn ids(sent: &[String]) -> Vec<String> {
        sent.iter().filter(|x| x.starts_with("<?xml")).map(|x| x.split("Id=\"").nth(1).unwrap().split('"').next().unwrap().to_string()).collect()
    }

    /// Phiên đầy đủ: (1) sự kiện kèm kết quả -> dùng luôn, KHÔNG gửi 403; (2) cùng kết quả lặp lại -> bỏ qua;
    /// (3) sự kiện không kèm dữ liệu -> đọc bằng lệnh 403.
    #[test]
    fn full_session_with_fake_dll() {
        let fake = Fake::new(vec![MEAS, MEAS, ""]);
        let (tx, rx) = channel();
        let log = std::env::temp_dir().join(format!("hz_i_{}.log", std::process::id()));
        let mut inst = InstrumentI::start(fake.clone(), tx, log.clone(), String::new(), || {});
        let a = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(&a, Event::ConnectedI { serial, identifier } if serial == "2088061" && identifier == "USB0"), "{a:?}");
        let b = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(b, Event::Result { t: Some(t), h: Some(h) } if t == 85.0 && h == 1.57), "{b:?}");
        let c = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(c, Event::Result { t: Some(t), h: Some(h) } if t == 84.5 && h == 1.60), "kết quả trùng phải bị bỏ qua: {c:?}");
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err(), "không được có kết quả thừa");
        assert!(inst.is_online());
        Device::stop(&mut inst);
        let sent = fake.sent.lock().unwrap().clone();
        assert_eq!(ids(&sent), vec!["4", "400", "403", "401"], "403 chỉ gửi cho sự kiện không kèm dữ liệu");
        assert!(sent[0].starts_with("init BykGardnerInstrumentUnits"));
        assert!(sent.iter().any(|x| x.contains("Name=\"Transmission\" Value=\"true\"") && x.contains("Name=\"Clarity\" Value=\"false\"")));
        assert_eq!(sent.last().unwrap(), "deinit");
        let logtext = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(logtext.contains("bỏ qua kết quả trùng"), "{logtext}");
        let _ = std::fs::remove_file(log);
    }

    /// Câu trả lời thật lấy từ hazegard_raw.log của máy i (2088061)
    const TIMEOUT_510: &str = r#"<?xml version="1.0" encoding="utf-8" ?><CommandResult Id="3" SourceId="1" DestinationId="11"><Error Code="510">Timeout happened. Message could not be received in time.</Error></CommandResult>"#;
    const OK_400: &str = r#"<?xml version="1.0" encoding="utf-8" ?><CommandResult Id="400" Name="OnlineStart"><Data><DataValueCollection><String Name="Result" Value="OK" /></DataValueCollection></Data></CommandResult>"#;
    const OK_401: &str = r#"<?xml version="1.0" encoding="utf-8" ?><CommandResult Id="401" Name="OnlineEnd"><Data><DataValueCollection><String Name="Result" Value="OK" /></DataValueCollection></Data></CommandResult>"#;
    const OK_4: &str = r#"<?xml version="1.0" encoding="utf-8" ?><CommandResult Id="4" Name="GetInstrumentInfo"><Data><DataValueCollection><String Name="SerialNumber" Value="2088061" /></DataValueCollection></Data></CommandResult>"#;

    #[test]
    fn reply_classification() {
        assert_eq!(classify_reply(OK_400, 400), Reply::Ok);
        assert_eq!(classify_reply(OK_400, 401), Reply::Stale(400));
        assert!(matches!(classify_reply(TIMEOUT_510, 400), Reply::Error(c, _) if c == ERR_TIMEOUT));
        assert_eq!(classify_reply("<CommandResult/>", 400), Reply::Ok);
    }

    /// Máy giả tái hiện sự cố 30/11: lệnh 400 hết giờ (510), câu trả lời của nó về trễ ở lệnh sau (lệch nhịp).
    struct Laggy {
        sent: Mutex<Vec<String>>,
        late: Mutex<Vec<&'static str>>,
        timed_out_once: Mutex<bool>,
    }
    impl ByKApi for Laggy {
        fn enable_tcpip(&self) {}
        fn set_ip_range(&self, _ip: [u8; 4]) {}
        fn init(&self, _n: &str, _k: &str) -> i32 { 0 }
        fn de_init(&self) {}
        fn register_event(&self, _id: i32) {}
        fn list_all(&self) -> Result<String, i32> { Ok(r#"<Instruments><Instrument Identifier="USB0"/></Instruments>"#.into()) }
        fn init_connection(&self, _i: &str) -> i32 { 0 }
        fn deinit_connection(&self, _i: &str) -> i32 { 0 }
        fn send_receive(&self, _i: &str, xml: &str) -> Result<String, i32> {
            self.sent.lock().unwrap().push(xml.to_string());
            let id = xml.split("Id=\"").nth(1).unwrap().split('"').next().unwrap();
            let mut late = self.late.lock().unwrap();
            if !late.is_empty() {
                return Ok(late.remove(0).to_string()); // câu trả lời trễ của lệnh trước
            }
            let mut t = self.timed_out_once.lock().unwrap();
            if id == "400" && !*t {
                *t = true;
                late.push(OK_400); // máy làm xong 400 nhưng trả lời quá giờ
                return Ok(TIMEOUT_510.into());
            }
            Ok(match id { "4" => OK_4, "400" => OK_400, "401" => OK_401, _ => "<CommandResult/>" }.to_string())
        }
        fn wait_event(&self) -> WaitResult {
            std::thread::sleep(Duration::from_millis(20));
            WaitResult::default()
        }
        fn cancel_wait(&self) {}
    }

    #[test]
    fn recovers_from_timeout_and_stale_reply() {
        let api = Arc::new(Laggy { sent: Mutex::new(vec![]), late: Mutex::new(vec![]), timed_out_once: Mutex::new(false) });
        let (tx, rx) = channel();
        let log = std::env::temp_dir().join(format!("hz_lag_{}.log", std::process::id()));
        let mut inst = InstrumentI::start(api.clone(), tx, log.clone(), String::new(), || {});
        let a = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(&a, Event::ConnectedI { .. }), "phải kết nối được sau khi đồng bộ lại: {a:?}");
        Device::stop(&mut inst);
        let sent = api.sent.lock().unwrap().clone();
        // 4, 400 (hết giờ) -> đồng bộ: 4 (nhận nhầm 400), 4 (đúng) -> gửi lại 400 -> ... -> 401 khi dừng
        // chưa có trạng thái nào từ máy -> không gửi 401 (giống phần mềm cũ)
        assert_eq!(ids(&sent), vec!["4", "400", "4", "4", "400"]);
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(text.contains("không trả lời kịp") && text.contains("đồng bộ lại với máy: OK"), "{text}");
        let _ = std::fs::remove_file(log);
    }

    /// Máy giả cho watchdog: phát các sự kiện trong kịch bản rồi chặn tới khi bị cancel_wait (như DLL thật).
    struct Hangy {
        sent: Mutex<Vec<String>>,
        script: Mutex<Vec<i32>>,
        inits: Mutex<u32>,
        /// lệnh 4 trả lỗi 510 cho tới lần init kế tiếp (giả lập máy treo)
        fail4: Mutex<bool>,
        fail4_after_connect: bool,
        cancels: (Mutex<u64>, Condvar),
    }
    impl Hangy {
        fn new(script: Vec<i32>, fail4_after_connect: bool) -> Arc<Self> {
            Arc::new(Self { sent: Mutex::new(vec![]), script: Mutex::new(script), inits: Mutex::new(0), fail4: Mutex::new(false), fail4_after_connect, cancels: (Mutex::new(0), Condvar::new()) })
        }
    }
    impl ByKApi for Hangy {
        fn enable_tcpip(&self) {}
        fn set_ip_range(&self, _ip: [u8; 4]) {}
        fn init(&self, _n: &str, _k: &str) -> i32 {
            *self.inits.lock().unwrap() += 1;
            *self.fail4.lock().unwrap() = false;
            self.sent.lock().unwrap().push("init".into());
            0
        }
        fn de_init(&self) { self.sent.lock().unwrap().push("deinit".into()); }
        fn register_event(&self, _id: i32) {}
        fn list_all(&self) -> Result<String, i32> { Ok(r#"<Instruments><Instrument Identifier="USB0"/></Instruments>"#.into()) }
        fn init_connection(&self, _i: &str) -> i32 { 0 }
        fn deinit_connection(&self, _i: &str) -> i32 { 0 }
        fn send_receive(&self, _i: &str, xml: &str) -> Result<String, i32> {
            self.sent.lock().unwrap().push(xml.to_string());
            let id = xml.split("Id=\"").nth(1).unwrap().split('"').next().unwrap();
            let mut f = self.fail4.lock().unwrap();
            let r = match id {
                "4" if *f => TIMEOUT_510,
                "4" => OK_4,
                "400" => {
                    if self.fail4_after_connect { *f = true; }
                    OK_400
                }
                "401" if *f => TIMEOUT_510,
                "401" => OK_401,
                "403" => MEAS2,
                _ => "<CommandResult/>",
            };
            Ok(r.to_string())
        }
        fn wait_event(&self) -> WaitResult {
            if let Some(code) = { let mut sc = self.script.lock().unwrap(); if sc.is_empty() { None } else { Some(sc.remove(0)) } } {
                std::thread::sleep(Duration::from_millis(20));
                return WaitResult { ev_type: EV_STATUS, ident: "USB0".into(), code, data: String::new() };
            }
            let (m, c) = &self.cancels;
            let mut g = m.lock().unwrap();
            let start = *g;
            while *g == start {
                g = c.wait_timeout(g, Duration::from_secs(5)).unwrap().0;
            }
            WaitResult::default()
        }
        fn cancel_wait(&self) {
            *self.cancels.0.lock().unwrap() += 1;
            self.cancels.1.notify_all();
        }
    }

    const FAST: Watchdog = Watchdog { busy_timeout: Duration::from_millis(200), heartbeat: Duration::from_millis(300), reconnect_pause: Duration::from_millis(20) };

    fn collect(rx: &std::sync::mpsc::Receiver<Event>, ms: u64) -> Vec<Event> {
        let end = std::time::Instant::now() + Duration::from_millis(ms);
        let mut v = vec![];
        while let Some(left) = end.checked_duration_since(std::time::Instant::now()) {
            match rx.recv_timeout(left) { Ok(e) => v.push(e), Err(_) => break }
        }
        v
    }

    /// Sự cố 04/12 20:35: máy báo "đang đo" rồi im luôn -> tự kết nối lại (như đóng/mở chương trình).
    #[test]
    fn watchdog_reconnects_when_measurement_never_finishes() {
        let api = Hangy::new(vec![ST_BUSY], false);
        let (tx, rx) = channel();
        let log = std::env::temp_dir().join(format!("hz_wd1_{}.log", std::process::id()));
        let wd = Watchdog { heartbeat: Duration::from_secs(60), ..FAST };
        let mut inst = InstrumentI::start_with(api.clone(), tx, log.clone(), String::new(), || {}, wd);
        let ev = collect(&rx, 1200);
        Device::stop(&mut inst);
        let connected = ev.iter().filter(|e| matches!(e, Event::ConnectedI { .. })).count();
        assert_eq!(connected, 2, "{ev:?}");
        assert!(ev.iter().any(|e| matches!(e, Event::Error(m) if m.contains("không báo đo xong"))), "{ev:?}");
        assert_eq!(*api.inits.lock().unwrap(), 2);
        let sent = api.sent.lock().unwrap().clone();
        assert_eq!(sent.iter().filter(|x| *x == "deinit").count(), 2, "{sent:?}");
        let _ = std::fs::remove_file(log);
    }

    /// Sự cố 04/12 07:37: bật Online được nhưng sau đó máy im, không trả lời lệnh -> kiểm tra định kỳ phát hiện, kết nối lại.
    #[test]
    fn watchdog_heartbeat_detects_silent_instrument() {
        let api = Hangy::new(vec![], true);
        let (tx, rx) = channel();
        let log = std::env::temp_dir().join(format!("hz_wd2_{}.log", std::process::id()));
        let mut inst = InstrumentI::start_with(api.clone(), tx, log.clone(), String::new(), || {}, FAST);
        let ev = collect(&rx, 1000);
        Device::stop(&mut inst);
        assert!(ev.iter().filter(|e| matches!(e, Event::ConnectedI { .. })).count() >= 2, "{ev:?}");
        assert!(ev.iter().any(|e| matches!(e, Event::Error(m) if m.contains("không trả lời lệnh kiểm tra"))), "{ev:?}");
        let _ = std::fs::remove_file(log);
    }

    /// Máy khỏe: kiểm tra định kỳ chỉ gửi lệnh 4, không kết nối lại, không báo lỗi.
    #[test]
    fn watchdog_heartbeat_quiet_when_instrument_ok() {
        let api = Hangy::new(vec![ST_PORT_HAZE, ST_BUSY, ST_MEASURE_END, ST_PORT_HAZE], false);
        let (tx, rx) = channel();
        let log = std::env::temp_dir().join(format!("hz_wd3_{}.log", std::process::id()));
        let mut inst = InstrumentI::start_with(api.clone(), tx, log.clone(), String::new(), || {}, FAST);
        let ev = collect(&rx, 1000);
        Device::stop(&mut inst);
        assert_eq!(ev.iter().filter(|e| matches!(e, Event::ConnectedI { .. })).count(), 1, "{ev:?}");
        assert!(!ev.iter().any(|e| matches!(e, Event::Error(_))), "{ev:?}");
        assert!(ev.iter().any(|e| matches!(e, Event::Result { .. })), "{ev:?}");
        let sent = api.sent.lock().unwrap().clone();
        assert!(ids(&sent).iter().filter(|x| *x == "4").count() >= 2, "phải có lệnh kiểm tra: {sent:?}");
        assert_eq!(*api.inits.lock().unwrap(), 1);
        let _ = std::fs::remove_file(log);
    }

    /// Máy thoát Online (calibration) -> tạm dừng, không tự bật lại; "Xong calibration" -> bật lại.
    #[test]
    fn calibration_pause_and_resume() {
        let api = Hangy::new(vec![ST_PORT_HAZE, ST_ONLINE_END], false);
        let (tx, rx) = channel();
        let log = std::env::temp_dir().join(format!("hz_cal_{}.log", std::process::id()));
        let wd = Watchdog { heartbeat: Duration::from_millis(150), ..FAST };
        let mut inst = InstrumentI::start_with(api.clone(), tx, log.clone(), String::new(), || {}, wd);
        let ev = collect(&rx, 500);
        assert!(ev.iter().any(|e| matches!(e, Event::Paused(_))), "{ev:?}");
        assert!(!inst.is_online());
        // đang calibration: không gửi lệnh bật Online, không kiểm tra định kỳ, không kết nối lại
        assert_eq!(ids(&api.sent.lock().unwrap()), vec!["4", "400"]);
        assert!(inst.set_calibration(false));
        let ev = collect(&rx, 300);
        assert!(ev.iter().any(|e| matches!(e, Event::ConnectedI { .. })), "{ev:?}");
        assert!(inst.is_online());
        // bấm "Calibration" từ chương trình: gửi 401, tạm dừng
        assert!(inst.set_calibration(true));
        let ev = collect(&rx, 300);
        assert!(ev.iter().any(|e| matches!(e, Event::Paused(_))), "{ev:?}");
        Device::stop(&mut inst);
        let sent = api.sent.lock().unwrap().clone();
        // (lệnh 4 sau khi bật lại là kiểm tra định kỳ bình thường)
        let main: Vec<String> = ids(&sent).into_iter().skip(1).filter(|x| x != "4").collect();
        assert_eq!(main, vec!["400", "400", "401"], "{sent:?}");
        assert_eq!(*api.inits.lock().unwrap(), 1, "không khởi tạo lại DLL");
        let _ = std::fs::remove_file(log);
    }

    /// Thoát chương trình: như phần mềm cũ — chờ lần đo đang dở xong, gửi 401, KHÔNG cancel/deInit.
    #[test]
    fn exit_like_old_client() {
        let api = Hangy::new(vec![ST_PORT_HAZE, ST_BUSY], false);
        let (tx, rx) = channel();
        let log = std::env::temp_dir().join(format!("hz_ex_{}.log", std::process::id()));
        let wd = Watchdog { heartbeat: Duration::from_secs(60), busy_timeout: Duration::from_secs(60), ..FAST };
        let mut inst = InstrumentI::start_with(api.clone(), tx, log.clone(), String::new(), || {}, wd);
        let _ = collect(&rx, 200);
        // máy đang đo (BUSY): thoát phải chờ "đo xong" rồi mới gửi 401
        let api2 = api.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            api2.script.lock().unwrap().push(ST_MEASURE_END);
            api2.cancel_wait(); // đánh thức lần chờ hiện tại của máy giả để nó phát sự kiện kế tiếp
        });
        let t0 = std::time::Instant::now();
        inst.close_for_exit();
        t.join().unwrap();
        assert!(t0.elapsed() >= Duration::from_millis(250), "phải chờ đo xong");
        let sent = api.sent.lock().unwrap().clone();
        assert_eq!(ids(&sent), vec!["4", "400", "403", "401"], "{sent:?}");
        assert!(!sent.iter().any(|x| x == "deinit"), "không giải phóng DLL khi thoát: {sent:?}");
        let _ = std::fs::remove_file(log);
    }

    /// Thử marshalling của DllApi thật bằng thư viện giả biên dịch bằng gcc (chỉ Linux, cần gcc).
    #[cfg(target_os = "linux")]
    #[test]
    fn real_dllapi_against_fake_shared_lib() {
        let dir = std::env::temp_dir().join(format!("hz_fakelib_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let c = dir.join("fake.c");
        std::fs::write(&c, FAKE_C).unwrap();
        let so = dir.join("BYKCommunication.dll");
        let ok = std::process::Command::new("gcc").args(["-shared", "-fPIC", "-o"]).arg(&so).arg(&c).status().map(|s| s.success()).unwrap_or(false);
        if !ok {
            panic!("gcc không biên dịch được thư viện giả");
        }
        let api = dll::DllApi::load_path(&so, false).unwrap();
        api.enable_tcpip();
        assert_eq!(api.init("BykGardnerInstrumentUnits", "BYKUnits81!654"), 0);
        assert_eq!(api.init("sai", "sai"), 7);
        assert!(api.list_all().unwrap().contains("Identifier=\"USB0\""));
        let r = api.send_receive("USB0", &command_xml(4, "")).unwrap();
        assert_eq!(parse_serial(&r), "2088061");
        assert_eq!(api.send_receive("USB0", "bad").unwrap_err(), 5);
        let w = api.wait_event();
        assert_eq!((w.ev_type, w.ident.as_str(), w.code, w.data.as_str()), (EV_STATUS, "USB0", ST_MEASURE_END, "<x/>"));
        api.de_init();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(target_os = "linux")]
    const FAKE_C: &str = r#"
#include <string.h>
#include <stdio.h>
int init(const char*n,const char*k);
int init(const char*n,const char*k){ return (strcmp(n,"BykGardnerInstrumentUnits")==0 && strcmp(k,"BYKUnits81!654")==0)?0:7; }
int deInit(void);
int deInit(void){ return 0; }
void enableTCPIPConnections(void);
void enableTCPIPConnections(void){}
void setIPAddressRange(const unsigned char*b);
void setIPAddressRange(const unsigned char*b){}
int registerEventMessage(int e);
int registerEventMessage(int e){ return 0; }
int listAllInstruments(unsigned char*buf, unsigned int size, int*n);
int listAllInstruments(unsigned char*buf, unsigned int size, int*n){ const char*s="<Instruments><Instrument Identifier=\"USB0\"/></Instruments>"; strcpy((char*)buf,s); *n=(int)strlen(s); return 0; }
int initConnection(const char*i);
int initConnection(const char*i){ return 0; }
int deinitConnection(const char*i){ return 0; }
int SendReceive(const char*i,const char*x,unsigned int len,unsigned char*buf,unsigned int size,int*n);
int SendReceive(const char*i,const char*x,unsigned int len,unsigned char*buf,unsigned int size,int*n){
  if(strncmp(x,"<?xml",5)!=0 || len!=strlen(x)) return 5;
  const char*s="<CommandResult><Data><DataValueCollection><DataValue Name=\"SerialNumber\" Value=\"2088061\"/></DataValueCollection></Data></CommandResult>";
  strcpy((char*)buf,s); *n=(int)strlen(s); return 0; }
int waitForEventDataEx(int mask,int*ev,unsigned char*ident,unsigned int isz,int*code,unsigned char*data,unsigned int dsz,int*dlen);
int waitForEventDataEx(int mask,int*ev,unsigned char*ident,unsigned int isz,int*code,unsigned char*data,unsigned int dsz,int*dlen){
  if(mask!=7||isz!=60||dsz!=5125) return 9; *ev=4; strcpy((char*)ident,"USB0"); *code=-2147483236; strcpy((char*)data,"<x/>"); *dlen=4; return 0; }
void cancelWaitForEvent(void);
void cancelWaitForEvent(void){}
"#;
}
