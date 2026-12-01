// 터미널 화면 위젯: vt100으로 출력을 해석해 egui에 그리고, 키 입력을 터미널 바이트로 바꿔 보냄.
// 원격 터미널(LAN Share)과 SSH가 같은 위젯을 씀.
use crate::client::Peer;
use crate::net::Chan;
use eframe::egui::{self, Color32, Event, FontId, ImeEvent, Key, Modifiers, Rect, Sense, Vec2};
use std::io;
use std::num::NonZeroU16;
use std::sync::{mpsc, Arc, Mutex};
use std::thread;

pub enum Input { Data(Vec<u8>), Resize(u16, u16) }

pub struct Screen { pub parser: vt100::Parser, pub alive: bool }

pub struct Term {
    pub screen: Arc<Mutex<Screen>>,
    send: Box<dyn Fn(Input) + Send>,
    size: (u16, u16),
    focus_once: bool,
}

fn nz(v: u16) -> NonZeroU16 { NonZeroU16::new(v.max(1)).unwrap() }

pub fn new_screen(cols: u16, rows: u16) -> Arc<Mutex<Screen>> {
    Arc::new(Mutex::new(Screen { parser: vt100::Parser::new(nz(rows), nz(cols), 5000), alive: true }))
}

impl Term {
    pub fn new(cols: u16, rows: u16, screen: Arc<Mutex<Screen>>, send: Box<dyn Fn(Input) + Send>) -> Self {
        Term { screen, send, size: (cols, rows), focus_once: true }
    }

    pub fn alive(&self) -> bool { self.screen.lock().unwrap().alive }

    pub fn ui(&mut self, ui: &mut egui::Ui) {
        let font = FontId::monospace(14.0);
        let (cw, rh) = ui.ctx().fonts_mut(|f| (f.glyph_width(&font, 'M'), f.row_height(&font)));
        let (rect, resp) = ui.allocate_exact_size(ui.available_size(), Sense::click());
        if resp.clicked() || std::mem::take(&mut self.focus_once) { resp.request_focus(); }
        let focused = resp.has_focus();
        let inner = rect.shrink(4.0);
        let cols = ((inner.width() / cw).floor() as u16).max(10);
        let rows = ((inner.height() / rh).floor() as u16).max(3);

        let mut sc = self.screen.lock().unwrap();
        if (cols, rows) != self.size {
            self.size = (cols, rows);
            sc.parser.screen_mut().set_size(nz(rows), nz(cols));
            (self.send)(Input::Resize(cols, rows));
        }

        // 입력
        if focused {
            ui.memory_mut(|m| m.set_focus_lock_filter(resp.id, egui::EventFilter { tab: true, horizontal_arrows: true, vertical_arrows: true, escape: true }));
            let mut out = Vec::new();
            for e in ui.input(|i| i.events.clone()) {
                match e {
                    Event::Text(t) | Event::Ime(ImeEvent::Commit(t)) => out.extend(t.bytes()),
                    Event::Paste(t) => out.extend(t.replace("\r\n", "\r").replace('\n', "\r").bytes()),
                    // egui는 Ctrl+C/X를 복사·잘라내기로 바꿔 보냄: 맥이 아니면 터미널 인터럽트로 되돌림
                    Event::Copy if cfg!(target_os = "macos") => ui.ctx().copy_text(sc.parser.screen().contents()),
                    Event::Copy => out.push(3),
                    Event::Cut if !cfg!(target_os = "macos") => out.push(0x18),
                    Event::Key { key, pressed: true, modifiers, .. } => {
                        if let Some(b) = key_bytes(key, modifiers) { out.extend(b); }
                    }
                    _ => {}
                }
            }
            let scroll = ui.input(|i| i.smooth_scroll_delta.y);
            if scroll != 0.0 && resp.hovered() {
                let s = sc.parser.screen().scrollback() as i64 + (scroll / rh).round() as i64;
                sc.parser.screen_mut().set_scrollback(s.max(0) as usize);
            }
            if !out.is_empty() {
                sc.parser.screen_mut().set_scrollback(0);
                (self.send)(Input::Data(out));
            }
            let (cr, cc) = sc.parser.screen().cursor_position();
            let cur = Rect::from_min_size(inner.min + Vec2::new(cc as f32 * cw, cr as f32 * rh), Vec2::new(cw, rh));
            ui.output_mut(|o| o.ime = Some(egui::output::IMEOutput { purpose: egui::IMEPurpose::Terminal, rect, cursor_rect: cur, should_interrupt_composition: false }));
        }

        // 그리기
        let p = ui.painter_at(rect);
        p.rect_filled(rect, 4.0, Color32::from_rgb(24, 24, 28));
        let s = sc.parser.screen();
        let (srows, scols) = (s.size().0.get(), s.size().1.get());
        for r in 0..srows {
            for c in 0..scols {
                let Some(cell) = s.cell(r, c) else { continue };
                if cell.is_wide_continuation() { continue; }
                let (mut fg, mut bg) = (color(cell.fgcolor(), true), color(cell.bgcolor(), false));
                if cell.inverse() { std::mem::swap(&mut fg, &mut bg); }
                let pos = inner.min + Vec2::new(c as f32 * cw, r as f32 * rh);
                let w = if cell.is_wide() { 2.0 } else { 1.0 } * cw;
                if bg != Color32::TRANSPARENT { p.rect_filled(Rect::from_min_size(pos, Vec2::new(w, rh)), 0.0, bg); }
                if cell.has_contents() {
                    let f = if cell.bold() { fg.gamma_multiply(1.25) } else { fg };
                    p.text(pos, egui::Align2::LEFT_TOP, cell.contents(), font.clone(), f);
                }
            }
        }
        if !s.hide_cursor() && s.scrollback() == 0 {
            let (cr, cc) = s.cursor_position();
            let cur = Rect::from_min_size(inner.min + Vec2::new(cc as f32 * cw, cr as f32 * rh), Vec2::new(cw, rh));
            let c = Color32::from_rgba_unmultiplied(220, 220, 220, if focused { 140 } else { 60 });
            if focused { p.rect_filled(cur, 0.0, c); } else { p.rect_stroke(cur, 0.0, (1.0, c), egui::StrokeKind::Inside); }
        }
        if !sc.alive {
            p.text(rect.right_top() + Vec2::new(-8.0, 8.0), egui::Align2::RIGHT_TOP, "연결 종료됨", FontId::proportional(14.0), Color32::LIGHT_RED);
        }
    }
}

fn key_bytes(k: Key, m: Modifiers) -> Option<Vec<u8>> {
    let s: &[u8] = match k {
        Key::Enter => b"\r",
        Key::Backspace => b"\x7f",
        Key::Tab if m.shift => b"\x1b[Z",
        Key::Tab => b"\t",
        Key::Escape => b"\x1b",
        Key::ArrowUp => b"\x1b[A",
        Key::ArrowDown => b"\x1b[B",
        Key::ArrowRight => b"\x1b[C",
        Key::ArrowLeft => b"\x1b[D",
        Key::Home => b"\x1b[H",
        Key::End => b"\x1b[F",
        Key::Delete => b"\x1b[3~",
        Key::Insert => b"\x1b[2~",
        Key::PageUp => b"\x1b[5~",
        Key::PageDown => b"\x1b[6~",
        _ if m.ctrl && !m.alt => {
            // Ctrl+문자 → 제어 문자 (Ctrl+C = 0x03 …)
            let n = k.name().as_bytes();
            return match n {
                [c] if c.is_ascii_alphabetic() => Some(vec![c.to_ascii_uppercase() - b'A' + 1]),
                b"[" => Some(vec![0x1b]),
                b"\\" => Some(vec![0x1c]),
                b"]" => Some(vec![0x1d]),
                _ => None,
            };
        }
        _ => return None,
    };
    Some(s.to_vec())
}

fn color(c: vt100::Color, fg: bool) -> Color32 {
    const BASE: [(u8, u8, u8); 16] = [
        (0, 0, 0), (205, 49, 49), (13, 188, 121), (229, 229, 16), (36, 114, 200), (188, 63, 188), (17, 168, 205), (229, 229, 229),
        (102, 102, 102), (241, 76, 76), (35, 209, 139), (245, 245, 67), (59, 142, 234), (214, 112, 214), (41, 184, 219), (255, 255, 255),
    ];
    match c {
        vt100::Color::Default => if fg { Color32::from_rgb(220, 220, 220) } else { Color32::TRANSPARENT },
        vt100::Color::Rgb(r, g, b) => Color32::from_rgb(r, g, b),
        vt100::Color::Idx(i) if i < 16 => { let (r, g, b) = BASE[i as usize]; Color32::from_rgb(r, g, b) }
        vt100::Color::Idx(i) if i < 232 => {
            // 6×6×6 색 큐브
            let i = i - 16;
            let v = |x: u8| if x == 0 { 0 } else { 55 + x * 40 };
            Color32::from_rgb(v(i / 36), v(i / 6 % 6), v(i % 6))
        }
        vt100::Color::Idx(i) => { let g = 8 + (i - 232) * 10; Color32::from_rgb(g, g, g) }
    }
}

/// LAN Share 서버의 원격 터미널에 접속 (연결은 호출한 백그라운드 스레드에서 함)
pub fn remote(peer: &Peer, ctx: egui::Context) -> io::Result<Term> {
    let (cols, rows) = (100, 30);
    let Chan { mut tx, mut rx } = peer.term(cols, rows)?;
    let screen = new_screen(cols, rows);
    let (s, r) = mpsc::channel::<Input>();
    thread::spawn(move || {
        for i in r {
            let res = match i {
                Input::Data(d) => tx.data(&d),
                Input::Resize(c, rw) => tx.send(b'R', &[c.to_le_bytes(), rw.to_le_bytes()].concat()),
            };
            if res.is_err() { break; }
        }
        tx.close(); // 창을 닫으면 서버 쪽 셸도 종료됨
    });
    let sc = screen.clone();
    thread::spawn(move || {
        while let Ok((b'D', d)) = rx.recv() {
            sc.lock().unwrap().parser.process(d);
            ctx.request_repaint();
        }
        sc.lock().unwrap().alive = false;
        ctx.request_repaint();
    });
    Ok(Term::new(cols, rows, screen, Box::new(move |i| { let _ = s.send(i); })))
}

#[cfg(test)]
mod t {
    use super::*;
    #[test]
    fn keys() {
        let ctrl = Modifiers { ctrl: true, ..Default::default() };
        assert_eq!(key_bytes(Key::C, ctrl), Some(vec![3]));
        assert_eq!(key_bytes(Key::Enter, Modifiers::NONE), Some(b"\r".to_vec()));
        assert_eq!(key_bytes(Key::ArrowUp, Modifiers::NONE), Some(b"\x1b[A".to_vec()));
        assert_eq!(key_bytes(Key::A, Modifiers::NONE), None, "일반 글자는 Text 이벤트로 옴");
    }
    /// 실제 셸을 암호화 채널로 띄워 명령 실행 결과가 화면에 나오는지 확인
    #[test]
    fn remote_shell() {
        use crate::server::{serve, Cfg};
        use std::sync::atomic::AtomicBool;
        let key = crate::net::new_key();
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        let cfg = Arc::new(Cfg { root: Some(std::env::temp_dir()), psk: crate::net::psk(&key).unwrap(), auto_quit: false, allow_term: true });
        thread::spawn(move || serve(l, cfg, Arc::new(AtomicBool::new(false))));
        let t = remote(&Peer { addr, key }, egui::Context::default()).unwrap();
        (t.send)(Input::Data(b"echo LANSHARE_$((40+2))\r".to_vec()));
        let ok = (0..100).any(|_| {
            thread::sleep(std::time::Duration::from_millis(50));
            t.screen.lock().unwrap().parser.screen().contents().contains("LANSHARE_42")
        });
        assert!(ok, "셸 출력이 안 보임: {}", t.screen.lock().unwrap().parser.screen().contents());
    }
    #[test]
    fn colors() {
        assert_eq!(color(vt100::Color::Idx(196), true), Color32::from_rgb(255, 0, 0));
        assert_eq!(color(vt100::Color::Idx(232), true), Color32::from_rgb(8, 8, 8));
        assert_eq!(color(vt100::Color::Default, false), Color32::TRANSPARENT);
    }
}
