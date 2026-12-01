// LAN Share: 더블클릭 → GUI (공유하기 / 접속하기 / SSH / WOL).
// 창 없이 서버만: lanshare <공유폴더> [포트] [auto=다운로드 끝나면 종료]
#![cfg_attr(windows, windows_subsystem = "windows")] // Windows에서 검은 콘솔창 숨김
mod client;
mod conf;
mod net;
mod server;
mod ssh;
mod term;
mod zip;

use client::{Info, Item, Peer, Progress};
use conf::Conf;
use eframe::egui::{self, Color32, RichText};
use server::{Cfg, DEFAULT_PORT};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use term::Term;

fn main() -> eframe::Result {
    let a: Vec<String> = std::env::args().collect();
    if a.len() > 1 {
        headless(&a);
        return Ok(());
    }
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([960.0, 680.0]).with_title("LAN Share"),
        ..Default::default()
    };
    eframe::run_native("LAN Share", opts, Box::new(|cc| { korean_font(&cc.egui_ctx); Ok(Box::new(App::new())) }))
}

/// 창 없이 서버만 실행. 보안 키는 설정 파일에 저장해 재시작해도 같게 유지.
fn headless(a: &[String]) {
    let root = std::fs::canonicalize(&a[1]).expect("공유 폴더를 찾을 수 없습니다");
    let port = a[2..].iter().find_map(|x| x.parse().ok()).unwrap_or(DEFAULT_PORT);
    let auto_quit = a[2..].iter().any(|x| x == "auto");
    let mut conf = Conf::load();
    let mut key = conf.get("server.key");
    if net::psk(&key).is_none() { key = net::new_key(); conf.set("server.key", &key); conf.save(); }
    let l = TcpListener::bind(("0.0.0.0", port)).expect("포트를 열 수 없습니다");
    println!("공유 폴더: {}", root.display());
    for ip in server::lan_ips() { println!("접속 주소: {ip}:{port}"); }
    println!("보안 키:   {key}");
    let cfg = Cfg { root: Some(root), psk: net::psk(&key).unwrap(), auto_quit, allow_term: false };
    server::serve(l, Arc::new(cfg), Arc::new(AtomicBool::new(false)));
}

/// egui 기본 폰트엔 한글이 없어서 OS 폰트를 불러옴
fn korean_font(ctx: &egui::Context) {
    let mut f = egui::FontDefinitions::default();
    for p in ["C:\\Windows\\Fonts\\malgun.ttf", "/System/Library/Fonts/AppleSDGothicNeo.ttc", "/System/Library/Fonts/Supplemental/AppleGothic.ttf"] {
        if let Ok(b) = std::fs::read(p) {
            f.font_data.insert("ko".into(), egui::FontData::from_owned(b).into());
            for fam in f.families.values_mut() { fam.push("ko".into()); }
            break;
        }
    }
    ctx.set_fonts(f);
}

fn red(t: impl Into<String>) -> RichText { RichText::new(t).color(Color32::from_rgb(210, 60, 60)) }

fn size_str(b: u64) -> String {
    let f = b as f64;
    match b {
        0..1024 => format!("{b} B"),
        1024..1_048_576 => format!("{:.1} KB", f / 1024.0),
        1_048_576..1_073_741_824 => format!("{:.1} MB", f / 1_048_576.0),
        _ => format!("{:.2} GB", f / 1_073_741_824.0),
    }
}

#[derive(PartialEq, Clone, Copy)]
enum Tab { Share, Connect, Ssh, Wol }

struct App { tab: Tab, conf: Conf, share: ShareUi, conn: ConnUi, ssh: SshUi, wol: WolUi }

impl App {
    fn new() -> Self {
        let mut conf = Conf::load();
        let share = ShareUi::new(&mut conf);
        let conn = ConnUi::new(&conf);
        let ssh = SshUi::new(&conf);
        App { tab: Tab::Share, conf, share, conn, ssh, wol: WolUi::default() }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.conn.poll(&ctx, &mut self.conf);
        self.ssh.poll();
        egui::CentralPanel::default().show(ui, |ui| {
            ui.horizontal(|ui| {
                for (t, name) in [(Tab::Share, "📤 공유하기"), (Tab::Connect, "📥 접속하기"), (Tab::Ssh, "🖥 SSH"), (Tab::Wol, "⏻ WOL")] {
                    ui.selectable_value(&mut self.tab, t, RichText::new(name).size(16.0));
                }
            });
            ui.separator();
            match self.tab {
                Tab::Share => self.share.ui(ui, &mut self.conf),
                Tab::Connect => self.conn.ui(ui, &ctx, &mut self.conf),
                Tab::Ssh => self.ssh.ui(ui, &ctx, &mut self.conf),
                Tab::Wol => self.wol.ui(ui, &mut self.conf),
            }
        });
        if self.conn.jobs.iter().any(|j| j.running()) { ctx.request_repaint_after(Duration::from_millis(200)); }
    }
}

// ───────────────────────── 공유하기 ─────────────────────────

struct Running { stop: Arc<AtomicBool>, port: u16, addrs: Vec<String> }

struct ShareUi {
    folder: String,
    whole: bool,
    auto_quit: bool,
    allow_term: bool,
    key: String,
    port: String,
    mac: String,
    run: Option<Running>,
    err: String,
}

impl ShareUi {
    fn new(conf: &mut Conf) -> Self {
        let home = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")).unwrap_or(".".into());
        let mut key = conf.get("server.key");
        if net::psk(&key).is_none() { key = net::new_key(); conf.set("server.key", &key); conf.save(); }
        let g = |k: &str, d: String| Some(conf.get(k)).filter(|v| !v.is_empty()).unwrap_or(d);
        ShareUi {
            folder: g("server.folder", home),
            whole: conf.get("server.whole") == "1",
            auto_quit: conf.get("server.auto") == "1",
            allow_term: conf.get("server.term") == "1",
            key,
            port: g("server.port", DEFAULT_PORT.to_string()),
            mac: server::mac(),
            run: None,
            err: String::new(),
        }
    }

    fn start(&mut self, conf: &mut Conf) {
        self.err.clear();
        let Ok(port) = self.port.trim().parse::<u16>() else { return self.err = "포트 번호가 잘못되었습니다".into() };
        let Some(psk) = net::psk(&self.key) else { return self.err = "보안 키가 올바르지 않습니다. [새 키]를 누르세요".into() };
        let root = if !self.whole {
            match std::fs::canonicalize(&self.folder) {
                Ok(p) if p.is_dir() => Some(p),
                _ => return self.err = "폴더를 찾을 수 없습니다".into(),
            }
        } else if cfg!(windows) { None } else { Some(PathBuf::from("/")) };
        let l = match TcpListener::bind(("0.0.0.0", port)) {
            Ok(l) => l,
            Err(e) => return self.err = format!("포트 {port}를 열 수 없습니다: {e}"),
        };
        for (k, v) in [("server.folder", self.folder.clone()), ("server.port", port.to_string()), ("server.key", self.key.clone())] { conf.set(k, &v); }
        for (k, v) in [("server.whole", self.whole), ("server.auto", self.auto_quit), ("server.term", self.allow_term)] { conf.set(k, if v { "1" } else { "" }); }
        conf.save();
        let stop = Arc::new(AtomicBool::new(false));
        let cfg = Arc::new(Cfg { root, psk, auto_quit: self.auto_quit, allow_term: self.allow_term });
        let s = stop.clone();
        thread::spawn(move || server::serve(l, cfg, s));
        self.run = Some(Running { stop, port, addrs: server::lan_ips().into_iter().map(|ip| format!("{ip}:{port}")).collect() });
    }

    fn stop(&mut self) {
        if let Some(r) = self.run.take() {
            r.stop.store(true, Ordering::Relaxed);
            let _ = TcpStream::connect(("127.0.0.1", r.port)); // accept()를 깨워서 루프 종료
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, conf: &mut Conf) {
        let running = self.run.is_some();
        ui.add_enabled_ui(!running, |ui| {
            ui.checkbox(&mut self.whole, if cfg!(windows) { "PC 전체 공유 (모든 드라이브 C:, D: …)" } else { "PC 전체 공유 (/ 전체)" });
            ui.add_enabled_ui(!self.whole, |ui| ui.horizontal(|ui| {
                ui.label("공유 폴더");
                ui.add(egui::TextEdit::singleline(&mut self.folder).desired_width(420.0));
                if ui.button("선택…").clicked() {
                    if let Some(p) = rfd::FileDialog::new().set_directory(&self.folder).pick_folder() { self.folder = p.display().to_string(); }
                }
            }));
            ui.checkbox(&mut self.auto_quit, "파일 다운로드가 끝나면 자동 종료");
            ui.checkbox(&mut self.allow_term, "원격 터미널 허용");
            if self.allow_term { ui.label(red("⚠ 보안 키를 가진 사람이 이 PC에서 명령을 실행할 수 있습니다. 믿는 사람에게만 키를 주세요.")); }
            ui.horizontal(|ui| {
                ui.label("포트");
                ui.add(egui::TextEdit::singleline(&mut self.port).desired_width(70.0));
            });
        });
        ui.horizontal(|ui| {
            ui.label("보안 키");
            ui.label(RichText::new(&self.key).monospace().size(16.0));
            if ui.button("복사").clicked() { ui.ctx().copy_text(self.key.clone()); }
            if ui.add_enabled(!running, egui::Button::new("새 키")).on_hover_text("이전 키로는 더 이상 접속할 수 없게 됩니다").clicked() {
                self.key = net::new_key();
                conf.set("server.key", &self.key);
                conf.save();
            }
        });
        ui.add_space(10.0);
        if running {
            if ui.add(egui::Button::new("■ 공유 중지").min_size([150.0, 34.0].into())).clicked() { self.stop(); }
        } else if ui.add(egui::Button::new("▶ 공유 시작").min_size([150.0, 34.0].into())).clicked() {
            self.start(conf);
        }
        if let Some(r) = &self.run {
            ui.add_space(10.0);
            if r.addrs.is_empty() {
                ui.label(red("네트워크 주소를 찾지 못했습니다. 랜선이나 와이파이 연결을 확인하세요."));
            } else {
                ui.label("다른 PC의 LAN Share → [접속하기]에 아래 접속 정보를 붙여 넣으세요 (안 되면 다음 주소):");
            }
            for a in &r.addrs {
                ui.horizontal(|ui| {
                    ui.monospace(a);
                    if ui.button("접속 정보 복사").on_hover_text("주소와 보안 키를 함께 복사").clicked() { ui.ctx().copy_text(format!("{a} {}", self.key)); }
                });
            }
            ui.small("모든 통신은 보안 키로 암호화됩니다. 접속이 안 되면 이 PC 방화벽에서 lanshare를 허용하세요.");
        }
        if !self.mac.is_empty() {
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.label(format!("이 PC의 MAC 주소 (WOL용): {}", self.mac));
                if ui.small_button("복사").clicked() { ui.ctx().copy_text(self.mac.clone()); }
            });
        }
        if !self.err.is_empty() { ui.label(red(&self.err)); }
    }
}

// ───────────────────────── 접속하기 ─────────────────────────

struct Job { label: String, p: Progress, t0: Instant, result: Mutex<Option<(Result<(), String>, Instant)>> }

impl Job {
    fn running(&self) -> bool { self.result.lock().unwrap().is_none() }
}

enum Ev { Connected(Peer, Info), Listed(String, Vec<Item>), Err(String), Changed, Term(Term), Info(String) }

enum Confirm { Del(String, bool), Quit }

#[derive(PartialEq)]
enum View { Files, Term }

struct ConnUi {
    addr: String,
    key: String,
    peer: Option<Peer>,
    info: Option<Info>,
    cwd: String,
    items: Vec<Item>,
    status: String,
    busy: bool,
    tx: mpsc::Sender<Ev>,
    rx: mpsc::Receiver<Ev>,
    jobs: Vec<Arc<Job>>,
    view: View,
    term: Option<Term>,
    new_dir: String,
    confirm: Option<Confirm>,
}

impl ConnUi {
    fn new(conf: &Conf) -> Self {
        let (tx, rx) = mpsc::channel();
        ConnUi {
            addr: conf.get("client.addr"), key: conf.get("client.key"), peer: None, info: None, cwd: String::new(), items: Vec::new(),
            status: String::new(), busy: false, tx, rx, jobs: Vec::new(), view: View::Files, term: None, new_dir: String::new(), confirm: None,
        }
    }

    fn join(&self, name: &str) -> String { if self.cwd.is_empty() { name.into() } else { format!("{}/{name}", self.cwd) } }

    /// 백그라운드에서 서버 작업 실행, 결과는 이벤트로 받음
    fn bg(&mut self, f: impl FnOnce(&Peer) -> Result<Ev, String> + Send + 'static) {
        let Some(peer) = self.peer.clone() else { return };
        let tx = self.tx.clone();
        self.busy = true;
        thread::spawn(move || { let _ = tx.send(f(&peer).unwrap_or_else(Ev::Err)); });
    }

    fn list(&mut self, dir: String) {
        self.bg(move |p| p.ls(&dir).map(|v| Ev::Listed(dir, v)).map_err(|e| e.to_string()));
    }

    fn connect(&mut self, ctx: &egui::Context) {
        // "주소 키" 형태로 붙여 넣은 접속 정보를 나눔
        let parts: Vec<String> = self.addr.split_whitespace().map(String::from).collect();
        if parts.len() == 2 { self.addr = parts[0].clone(); self.key = parts[1].clone(); }
        let mut addr = self.addr.trim().to_string();
        if !addr.contains(':') { addr = format!("{addr}:{DEFAULT_PORT}"); }
        if net::psk(&self.key).is_none() { return self.status = "보안 키 형식이 올바르지 않습니다 (공유하는 PC 화면의 키를 그대로 입력)".into(); }
        let peer = Peer { addr, key: self.key.trim().to_string() };
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        self.busy = true;
        self.status = "접속 중…".into();
        thread::spawn(move || {
            let ev = match peer.info() {
                Ok(i) => Ev::Connected(peer, i),
                Err(e) => Ev::Err(format!("접속 실패: {e}")),
            };
            let _ = tx.send(ev);
            ctx.request_repaint();
        });
    }

    fn poll(&mut self, ctx: &egui::Context, conf: &mut Conf) {
        while let Ok(ev) = self.rx.try_recv() {
            self.busy = false;
            match ev {
                Ev::Connected(p, i) => {
                    conf.set("client.addr", &p.addr);
                    conf.set("client.key", &p.key);
                    conf.save();
                    self.addr = p.addr.clone();
                    self.peer = Some(p);
                    self.info = Some(i);
                    self.status.clear();
                    self.list(String::new());
                }
                Ev::Listed(dir, items) => { self.cwd = dir; self.items = items; self.status.clear(); }
                Ev::Err(e) => self.status = e,
                Ev::Info(m) => self.status = m,
                Ev::Changed => self.list(self.cwd.clone()),
                Ev::Term(t) => { self.term = Some(t); self.view = View::Term; }
            }
            ctx.request_repaint();
        }
    }

    fn job(&mut self, ctx: &egui::Context, label: String, f: impl FnOnce(&Peer, &Progress) -> std::io::Result<()> + Send + 'static) {
        let Some(peer) = self.peer.clone() else { return };
        let job = Arc::new(Job { label, p: Progress::default(), t0: Instant::now(), result: Mutex::new(None) });
        self.jobs.push(job.clone());
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        thread::spawn(move || {
            let r = f(&peer, &job.p).map_err(|e| e.to_string());
            *job.result.lock().unwrap() = Some((r, Instant::now()));
            let _ = tx.send(Ev::Changed);
            ctx.request_repaint();
        });
    }

    fn upload(&mut self, ctx: &egui::Context, paths: Vec<PathBuf>) {
        for path in paths {
            let Some(name) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else { continue };
            if self.items.iter().any(|i| i.name == name) && !rfd::MessageDialog::new()
                .set_title("덮어쓰기")
                .set_description(format!("\"{name}\"이(가) 이미 있습니다. 덮어쓸까요?"))
                .set_buttons(rfd::MessageButtons::YesNo)
                .show()
                .eq(&rfd::MessageDialogResult::Yes)
            { continue; }
            let remote = self.join(&name);
            self.job(ctx, format!("⬆ {name}"), move |peer, p| {
                if path.is_dir() { return peer.put_dir(&path, &remote, p); }
                p.total.store(std::fs::metadata(&path)?.len(), Ordering::Relaxed);
                peer.put(&path, &remote, p)
            });
        }
    }

    fn download(&mut self, ctx: &egui::Context, name: String, dir: bool) {
        let file = if dir { format!("{name}.zip") } else { name.clone() };
        let Some(dest) = rfd::FileDialog::new().set_file_name(&file).save_file() else { return };
        let remote = self.join(&name);
        self.job(ctx, format!("⬇ {file}"), move |peer, p| if dir { peer.zip(&remote, &dest, p) } else { peer.get(&remote, &dest, p) });
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, conf: &mut Conf) {
        let Some(info) = &self.info else {
            ui.label("공유하는 PC의 [공유하기] 화면에서 [접속 정보 복사]를 눌러 받은 내용을 주소 칸에 붙여 넣으세요.");
            egui::Grid::new("connect").num_columns(2).show(ui, |ui| {
                ui.label("주소");
                ui.add(egui::TextEdit::singleline(&mut self.addr).hint_text("192.168.0.10:47700").desired_width(360.0));
                ui.end_row();
                ui.label("보안 키");
                ui.add(egui::TextEdit::singleline(&mut self.key).password(true).hint_text("XXXX-XXXX-XXXX-XXXX-XXXX-XXXX").desired_width(360.0));
                ui.end_row();
            });
            if ui.add_enabled(!self.busy, egui::Button::new("접속").min_size([120.0, 30.0].into())).clicked() { self.connect(ctx); }
            if self.busy { ui.spinner(); }
            if !self.status.is_empty() { ui.label(red(&self.status)); }
            return;
        };
        let (has_term, mac, auto_quit) = (info.term, info.mac.clone(), info.auto_quit);

        ui.horizontal(|ui| {
            ui.label(format!("🔒 접속됨: {}", self.peer.as_ref().map_or("", |p| p.addr.as_str())));
            if ui.button("연결 끊기").clicked() { self.peer = None; self.info = None; self.term = None; self.items.clear(); self.cwd.clear(); }
            ui.separator();
            ui.selectable_value(&mut self.view, View::Files, "📁 파일");
            ui.selectable_value(&mut self.view, View::Term, "🖥 터미널");
            ui.separator();
            if !mac.is_empty() && ui.button("WOL 목록에 추가").on_hover_text(format!("MAC {mac}")).clicked() {
                if !conf.wol.iter().any(|w| w.1 == mac) {
                    conf.wol.push((self.peer.as_ref().map_or(String::new(), |p| p.addr.clone()), mac.clone()));
                    conf.save();
                }
                self.status = "WOL 탭에 추가했습니다".into();
            }
            if ui.button("원격 종료").on_hover_text("상대 PC의 LAN Share 프로그램을 끕니다").clicked() { self.confirm = Some(Confirm::Quit); }
        });
        if auto_quit { ui.label(red("⚠ 이 공유는 다운로드가 한 번 끝나면 자동으로 종료됩니다. 여러 파일은 폴더째(ZIP) 받으세요.")); }
        if self.peer.is_none() { return; }
        if !self.status.is_empty() { ui.label(&self.status); }

        self.jobs_ui(ui);

        match self.view {
            View::Files => self.files_ui(ui, ctx),
            View::Term => {
                if !has_term {
                    ui.label("상대 PC의 [공유하기]에서 '원격 터미널 허용'을 켜야 사용할 수 있습니다.");
                } else if let Some(t) = &mut self.term {
                    let alive = t.alive();
                    if ui.button(if alive { "터미널 닫기" } else { "다시 열기" }).clicked() { self.term = None; }
                    else { t.ui(ui); }
                } else if ui.add_enabled(!self.busy, egui::Button::new("터미널 시작")).clicked() {
                    let c = ctx.clone();
                    self.bg(move |p| term::remote(p, c).map(Ev::Term).map_err(|e| e.to_string()));
                }
            }
        }

        if let Some(c) = &self.confirm {
            let text = match c {
                Confirm::Del(n, d) => format!("\"{n}\"{} 삭제할까요?\n되돌릴 수 없습니다.", if *d { " 폴더와 안의 모든 파일을" } else { "을(를)" }),
                Confirm::Quit => "상대 PC의 LAN Share를 종료할까요?\n다시 켜려면 그 PC에서 직접 실행해야 합니다.".into(),
            };
            let mut answer = None;
            egui::Modal::new(egui::Id::unique("lanshare-confirm")).show(ctx, |ui| {
                ui.label(text);
                ui.horizontal(|ui| {
                    if ui.button("확인").clicked() { answer = Some(true); }
                    if ui.button("취소").clicked() { answer = Some(false); }
                });
            });
            if let Some(yes) = answer {
                if let (true, Some(c)) = (yes, self.confirm.take()) {
                    match c {
                        Confirm::Del(n, _) => { let r = self.join(&n); self.bg(move |p| p.del(&r).map(|_| Ev::Changed).map_err(|e| e.to_string())); }
                        Confirm::Quit => self.bg(|p| p.quit().map(|_| Ev::Info("상대 PC의 공유를 종료했습니다".into())).map_err(|e| e.to_string())),
                    }
                }
                self.confirm = None;
            }
        }
    }

    fn jobs_ui(&mut self, ui: &mut egui::Ui) {
        if self.jobs.is_empty() { return; }
        ui.group(|ui| {
            for j in &self.jobs {
                let (done, total) = (j.p.done.load(Ordering::Relaxed), j.p.total.load(Ordering::Relaxed));
                let res = j.result.lock().unwrap();
                let end = res.as_ref().map_or_else(Instant::now, |r| r.1);
                let mbps = done as f64 / 1_048_576.0 / end.duration_since(j.t0).as_secs_f64().max(0.001);
                ui.horizontal(|ui| {
                    ui.label(&j.label);
                    match &*res {
                        None if total > 0 => { ui.add(egui::ProgressBar::new(done as f32 / total as f32).desired_width(260.0).show_percentage()); }
                        None => { ui.spinner(); ui.label(size_str(done)); }
                        Some((Ok(()), _)) => { ui.label(RichText::new("✓ 완료").color(Color32::from_rgb(40, 160, 80))); }
                        Some((Err(e), _)) => { ui.label(red(format!("✗ {e}"))); }
                    }
                    ui.label(format!("{mbps:.1} MB/s"));
                });
            }
            if self.jobs.iter().any(|j| !j.running()) && ui.small_button("끝난 작업 지우기").clicked() { self.jobs.retain(|j| j.running()); }
        });
    }

    fn files_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let dropped: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).collect());
        if !dropped.is_empty() { self.upload(ctx, dropped); }

        ui.horizontal(|ui| {
            if ui.button("🏠").clicked() { self.list(String::new()); }
            let mut acc = String::new();
            for part in self.cwd.clone().split('/').filter(|s| !s.is_empty()) {
                acc = if acc.is_empty() { part.into() } else { format!("{acc}/{part}") };
                ui.label("/");
                if ui.button(part).clicked() { self.list(acc.clone()); }
            }
            if self.busy { ui.spinner(); }
        });
        ui.horizontal(|ui| {
            if ui.button("⟳ 새로고침").clicked() { self.list(self.cwd.clone()); }
            if ui.button("⬆ 파일 올리기").clicked() {
                if let Some(v) = rfd::FileDialog::new().pick_files() { self.upload(ctx, v); }
            }
            if ui.button("⬆ 폴더 올리기").clicked() {
                if let Some(d) = rfd::FileDialog::new().pick_folder() { self.upload(ctx, vec![d]); }
            }
            if !self.cwd.is_empty() && ui.button("⬇ 이 폴더 전체 받기 (ZIP)").clicked() {
                let name = self.cwd.rsplit('/').next().unwrap_or("files").to_string();
                if let Some(dest) = rfd::FileDialog::new().set_file_name(format!("{name}.zip")).save_file() {
                    let remote = self.cwd.clone();
                    self.job(ctx, format!("⬇ {name}.zip"), move |peer, p| peer.zip(&remote, &dest, p));
                }
            }
            ui.add(egui::TextEdit::singleline(&mut self.new_dir).hint_text("새 폴더 이름").desired_width(140.0));
            if ui.add_enabled(!self.new_dir.trim().is_empty(), egui::Button::new("새 폴더")).clicked() {
                let r = self.join(self.new_dir.trim());
                self.new_dir.clear();
                self.bg(move |p| p.mkdir(&r).map(|_| Ev::Changed).map_err(|e| e.to_string()));
            }
        });
        ui.small("파일이나 폴더를 이 창에 끌어다 놓으면 현재 폴더로 올라갑니다.");
        ui.separator();

        let mut nav = None;
        let mut action = None;
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            egui::Grid::new("files").num_columns(3).striped(true).min_col_width(80.0).show(ui, |ui| {
                for it in &self.items {
                    if it.dir {
                        if ui.link(format!("📁 {}", it.name)).clicked() { nav = Some(self.join(&it.name)); }
                        ui.label("");
                    } else {
                        ui.label(format!("📄 {}", it.name));
                        ui.label(size_str(it.size));
                    }
                    ui.horizontal(|ui| {
                        let drive_root = self.cwd.is_empty() && self.info.as_ref().is_some_and(|i| i.drives);
                        if ui.small_button(if it.dir { "ZIP 받기" } else { "받기" }).clicked() { action = Some((it.name.clone(), it.dir, false)); }
                        if !drive_root && ui.small_button("삭제").clicked() { action = Some((it.name.clone(), it.dir, true)); }
                    });
                    ui.end_row();
                }
            });
            if self.items.is_empty() && !self.busy { ui.label("(비어 있음)"); }
        });
        if let Some(d) = nav { self.list(d); }
        match action {
            Some((n, d, true)) => self.confirm = Some(Confirm::Del(n, d)),
            Some((n, d, false)) => self.download(ctx, n, d),
            None => {}
        }
    }
}

// ───────────────────────── SSH ─────────────────────────

struct SshUi {
    p: ssh::Params,
    port: String,
    use_key: bool,
    pending: Option<mpsc::Receiver<Result<Term, ssh::Fail>>>,
    ask: Option<String>,
    msg: String,
    term: Option<Term>,
}

impl SshUi {
    fn new(conf: &Conf) -> Self {
        let p = ssh::Params {
            host: conf.get("ssh.host"), port: 22, user: conf.get("ssh.user"), password: String::new(),
            key_path: conf.get("ssh.key"), passphrase: String::new(), trust: None,
        };
        let port = Some(conf.get("ssh.port")).filter(|s| !s.is_empty()).unwrap_or("22".into());
        SshUi { use_key: !p.key_path.is_empty(), p, port, pending: None, ask: None, msg: String::new(), term: None }
    }

    fn poll(&mut self) {
        let Some(rx) = &self.pending else { return };
        let Ok(r) = rx.try_recv() else { return };
        self.pending = None;
        match r {
            Ok(t) => { self.term = Some(t); self.msg.clear(); }
            Err(ssh::Fail::Unknown(fp)) => self.ask = Some(fp),
            Err(ssh::Fail::Changed(fp)) => self.msg = format!(
                "⚠ 서버의 키가 예전과 다릅니다 ({fp}). 누군가 중간에서 가로채고 있을 수 있어 접속을 막았습니다. \
                 서버를 다시 설치한 게 확실하면 ~/.ssh/known_hosts에서 이 서버 줄을 지운 뒤 다시 접속하세요."),
            Err(ssh::Fail::Other(e)) => self.msg = e,
        }
    }

    fn start(&mut self, ctx: &egui::Context, conf: &mut Conf, trust: Option<String>) {
        let Ok(port) = self.port.trim().parse() else { return self.msg = "포트 번호가 잘못되었습니다".into() };
        let mut p = self.p.clone();
        p.port = port;
        p.trust = trust;
        p.host = p.host.trim().to_string();
        if !self.use_key { p.key_path.clear(); }
        for (k, v) in [("ssh.host", &p.host), ("ssh.user", &p.user), ("ssh.key", &p.key_path), ("ssh.port", &self.port)] { conf.set(k, v); }
        conf.save();
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        self.pending = Some(rx);
        self.msg = "접속 중…".into();
        thread::spawn(move || { let _ = tx.send(ssh::connect(p, ctx.clone())); ctx.request_repaint(); });
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, conf: &mut Conf) {
        if self.term.is_some() {
            ui.horizontal(|ui| {
                ui.label(format!("🖥 {}@{}", self.p.user, self.p.host));
                if ui.button("연결 끊기").clicked() { self.term = None; }
            });
            if let Some(t) = &mut self.term { t.ui(ui); }
            return;
        }
        egui::Grid::new("ssh").num_columns(2).show(ui, |ui| {
            ui.label("서버");
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut self.p.host).hint_text("192.168.0.20 또는 example.com").desired_width(260.0));
                ui.label("포트");
                ui.add(egui::TextEdit::singleline(&mut self.port).desired_width(50.0));
            });
            ui.end_row();
            ui.label("사용자");
            ui.add(egui::TextEdit::singleline(&mut self.p.user).desired_width(200.0));
            ui.end_row();
            ui.label("인증");
            ui.horizontal(|ui| {
                ui.radio_value(&mut self.use_key, false, "비밀번호");
                ui.radio_value(&mut self.use_key, true, "키 파일");
            });
            ui.end_row();
            if self.use_key {
                ui.label("키 파일");
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.p.key_path).hint_text("~/.ssh/id_ed25519").desired_width(260.0));
                    if ui.button("선택…").clicked() {
                        if let Some(f) = rfd::FileDialog::new().pick_file() { self.p.key_path = f.display().to_string(); }
                    }
                });
                ui.end_row();
                ui.label("키 암호");
                ui.add(egui::TextEdit::singleline(&mut self.p.passphrase).password(true).hint_text("없으면 비워 두세요").desired_width(200.0));
            } else {
                ui.label("비밀번호");
                ui.add(egui::TextEdit::singleline(&mut self.p.password).password(true).desired_width(200.0));
            }
            ui.end_row();
        });
        let busy = self.pending.is_some();
        if ui.add_enabled(!busy && self.ask.is_none(), egui::Button::new("접속").min_size([120.0, 30.0].into())).clicked() { self.start(ctx, conf, None); }
        if busy { ui.spinner(); }
        if let Some(fp) = self.ask.clone() {
            ui.group(|ui| {
                ui.label("처음 접속하는 서버입니다. 서버 관리자에게 받은 지문과 같은지 확인하세요:");
                ui.monospace(&fp);
                ui.horizontal(|ui| {
                    if ui.button("신뢰하고 접속").clicked() { self.ask = None; self.start(ctx, conf, Some(fp)); }
                    if ui.button("취소").clicked() { self.ask = None; self.msg.clear(); }
                });
            });
        }
        if !self.msg.is_empty() && !busy { ui.label(red(&self.msg)); }
        ui.add_space(8.0);
        ui.small("서버 키는 OpenSSH와 같은 ~/.ssh/known_hosts에 저장·확인됩니다. 비밀번호는 저장하지 않습니다.");
    }
}

// ───────────────────────── WOL ─────────────────────────

#[derive(Default)]
struct WolUi { name: String, mac: String, msg: String }

impl WolUi {
    fn ui(&mut self, ui: &mut egui::Ui, conf: &mut Conf) {
        ui.label("꺼져 있는 PC를 네트워크로 켭니다. 이 PC와 같은 공유기(망)에 있는 PC만 켤 수 있습니다.");
        ui.small("켜려는 PC의 BIOS와 랜카드 설정에서 Wake-on-LAN을 켜 두어야 합니다. 와이파이로만 연결된 PC는 대부분 안 됩니다.");
        ui.add_space(6.0);
        let mut remove = None;
        egui::Grid::new("wol").num_columns(3).striped(true).show(ui, |ui| {
            for (i, (n, m)) in conf.wol.iter().enumerate() {
                ui.label(n);
                ui.monospace(m);
                ui.horizontal(|ui| {
                    if ui.button("⏻ 깨우기").clicked() {
                        self.msg = match client::wake(m) {
                            Ok(()) => format!("{n}에 깨우기 신호를 보냈습니다. 켜지는 데 수십 초 걸릴 수 있습니다."),
                            Err(e) => format!("실패: {e}"),
                        };
                    }
                    if ui.small_button("삭제").clicked() { remove = Some(i); }
                });
                ui.end_row();
            }
        });
        if let Some(i) = remove { conf.wol.remove(i); conf.save(); }
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.add(egui::TextEdit::singleline(&mut self.name).hint_text("이름 (예: 사무실 PC)").desired_width(160.0));
            ui.add(egui::TextEdit::singleline(&mut self.mac).hint_text("AA:BB:CC:DD:EE:FF").desired_width(170.0));
            if ui.button("추가").clicked() {
                let hex = self.mac.chars().filter(|c| c.is_ascii_hexdigit()).count();
                if hex != 12 { self.msg = "MAC 주소는 16진수 12자리입니다 (예: AA:BB:CC:DD:EE:FF)".into(); }
                else {
                    conf.wol.push((if self.name.trim().is_empty() { self.mac.clone() } else { self.name.trim().into() }, self.mac.trim().to_uppercase()));
                    conf.save();
                    self.name.clear();
                    self.mac.clear();
                    self.msg.clear();
                }
            }
        });
        ui.small("공유하는 PC의 MAC 주소는 그 PC의 [공유하기] 화면에 나옵니다. [접속하기]에서 'WOL 목록에 추가'로도 넣을 수 있습니다.");
        if !self.msg.is_empty() { ui.label(&self.msg); }
    }
}
