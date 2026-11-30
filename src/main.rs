// LAN 파일 공유: 더블클릭 → GUI. 인자를 주면 창 없이 실행: lanshare <폴더> [포트] [접속키]
#![cfg_attr(windows, windows_subsystem = "windows")] // Windows에서 검은 콘솔창 숨김
mod server;
mod zip;

use eframe::egui;
use server::Cfg;
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

fn main() -> eframe::Result {
    let a: Vec<String> = std::env::args().collect();
    if a.len() > 1 {
        let root = std::fs::canonicalize(&a[1]).expect("공유 폴더를 찾을 수 없습니다");
        let port: u16 = a.get(2).map_or(8080, |s| s.parse().expect("포트 번호가 잘못되었습니다"));
        let key = a.get(3).cloned();
        let l = TcpListener::bind(("0.0.0.0", port)).expect("포트를 열 수 없습니다");
        println!("공유 폴더: {}\n접속 주소: {}", root.display(), server::urls(port, key.as_deref()).join("  또는  "));
        server::serve(l, Arc::new(Cfg { root: Some(root), key }), Arc::new(AtomicBool::new(false)));
        return Ok(());
    }
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([480.0, 340.0]).with_title("LAN Share"),
        ..Default::default()
    };
    eframe::run_native("LAN Share", opts, Box::new(|cc| { korean_font(&cc.egui_ctx); Ok(Box::new(App::new())) }))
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

struct Running { stop: Arc<AtomicBool>, port: u16, urls: Vec<String> }

struct App {
    folder: String,
    whole: bool,
    key: String,
    port: String,
    run: Option<Running>,
    err: String,
}

impl App {
    fn new() -> Self {
        let home = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")).unwrap_or(".".into());
        Self { folder: home, whole: false, key: random_key(), port: "8080".into(), run: None, err: String::new() }
    }

    fn start(&mut self) {
        self.err.clear();
        let Ok(port) = self.port.trim().parse::<u16>() else { return self.err = "포트 번호가 잘못되었습니다".into() };
        let key = Some(self.key.trim().to_string()).filter(|k| !k.is_empty());
        if self.whole && key.is_none() { return self.err = "PC 전체 공유는 접속 키가 꼭 필요합니다".into(); }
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
        let stop = Arc::new(AtomicBool::new(false));
        let (cfg, s) = (Arc::new(Cfg { root, key: key.clone() }), stop.clone());
        thread::spawn(move || server::serve(l, cfg, s));
        self.run = Some(Running { stop, port, urls: server::urls(port, key.as_deref()) });
    }

    fn stop(&mut self) {
        if let Some(r) = self.run.take() {
            r.stop.store(true, Ordering::Relaxed);
            let _ = TcpStream::connect(("127.0.0.1", r.port)); // accept()를 깨워서 루프 종료
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        egui::CentralPanel::default().show(ui, |ui| {
            ui.heading("LAN 파일 공유");
            ui.add_space(8.0);
            let running = self.run.is_some();
            ui.add_enabled_ui(!running, |ui| {
                ui.checkbox(&mut self.whole, if cfg!(windows) { "PC 전체 공유 (모든 드라이브 C:, D: …)" } else { "PC 전체 공유 (/ 전체)" });
                ui.add_enabled_ui(!self.whole, |ui| ui.horizontal(|ui| {
                    ui.label("공유 폴더");
                    ui.add(egui::TextEdit::singleline(&mut self.folder).desired_width(260.0));
                    if ui.button("선택…").clicked() {
                        if let Some(p) = rfd::FileDialog::new().set_directory(&self.folder).pick_folder() {
                            self.folder = p.display().to_string();
                        }
                    }
                }));
                ui.horizontal(|ui| {
                    ui.label("접속 키");
                    ui.add(egui::TextEdit::singleline(&mut self.key).desired_width(120.0));
                    ui.label("포트");
                    ui.add(egui::TextEdit::singleline(&mut self.port).desired_width(60.0));
                });
            });
            ui.add_space(10.0);
            if running {
                if ui.add(egui::Button::new("■ 공유 중지").min_size([140.0, 32.0].into())).clicked() { self.stop(); }
            } else if ui.add(egui::Button::new("▶ 공유 시작").min_size([140.0, 32.0].into())).clicked() {
                self.start();
            }
            if let Some(r) = &self.run {
                ui.add_space(10.0);
                if r.urls.is_empty() {
                    ui.colored_label(egui::Color32::from_rgb(200, 40, 40), "네트워크 주소를 찾지 못했습니다. 랜선이나 와이파이 연결을 확인하세요.");
                } else {
                    ui.label("다른 PC의 브라우저에서 아래 주소를 여세요 (안 되면 다음 주소):");
                }
                for url in &r.urls {
                    ui.horizontal(|ui| {
                        ui.monospace(url);
                        if ui.button("복사").clicked() { ctx.copy_text(url.clone()); }
                        if ui.button("열기").clicked() { open_browser(url); }
                    });
                }
                ui.small("접속이 안 되면: 이 PC 방화벽에서 lanshare 허용, 두 PC가 같은 공유기/망인지 확인");
            }
            if !self.err.is_empty() { ui.colored_label(egui::Color32::from_rgb(200, 40, 40), &self.err); }
        });
    }
}

fn open_browser(url: &str) {
    #[cfg(windows)]
    let _ = std::process::Command::new("explorer").arg(url).spawn();
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(url).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = std::process::Command::new("xdg-open").arg(url).spawn();
}

/// 외부 crate 없이 6자리 랜덤 키 (RandomState는 OS 난수로 시드됨)
fn random_key() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64));
    format!("{:06}", h.finish() % 1_000_000)
}
