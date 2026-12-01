// 공유 서버: 연결마다 Noise 핸드셰이크 → 요청 하나 처리. 키가 없으면 아무것도 볼 수 없음.
use crate::net::{self, err, Chan, Tx};
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

const BUF: usize = 1 << 20; // 1MB 복사 버퍼: LAN 대역폭을 채우기에 충분
pub const DEFAULT_PORT: u16 = 47700;

pub struct Cfg {
    /// None = PC 전체 (Windows: 모든 드라이브)
    pub root: Option<PathBuf>,
    pub psk: [u8; 32],
    /// 다운로드가 한 번 끝나면 진행 중인 전송이 모두 끝난 뒤 프로그램 종료
    pub auto_quit: bool,
    /// 키를 가진 사람이 이 PC의 셸을 쓸 수 있게 함
    pub allow_term: bool,
}

static ACTIVE: AtomicUsize = AtomicUsize::new(0);
static QUIT_WHEN_IDLE: AtomicBool = AtomicBool::new(false);

/// 마지막 응답 바이트가 상대에게 전달될 시간을 준 뒤 프로그램 종료
fn quit() -> ! {
    thread::sleep(std::time::Duration::from_millis(500));
    std::process::exit(0)
}

pub fn serve(l: TcpListener, cfg: Arc<Cfg>, stop: Arc<AtomicBool>) {
    for s in l.incoming() {
        if stop.load(Ordering::Relaxed) { break; }
        if let Ok(s) = s {
            let c = cfg.clone();
            ACTIVE.fetch_add(1, Ordering::SeqCst);
            thread::spawn(move || {
                if handle(s, &c).unwrap_or(false) && c.auto_quit { QUIT_WHEN_IDLE.store(true, Ordering::SeqCst); }
                if ACTIVE.fetch_sub(1, Ordering::SeqCst) == 1 && QUIT_WHEN_IDLE.load(Ordering::SeqCst) { quit(); }
            });
        }
    }
}

/// 이 PC의 LAN IP 목록. UDP connect는 패킷을 보내지 않고 라우팅 테이블로 출발 IP만 정함.
/// 인터넷이 없는 내부망에서도 찾도록 사설망 대역도 함께 확인함.
pub fn lan_ips() -> Vec<String> {
    let mut v: Vec<String> = Vec::new();
    for dst in ["8.8.8.8:80", "192.168.255.255:9", "10.255.255.255:9", "172.31.255.255:9"] {
        let ip = UdpSocket::bind("0.0.0.0:0").and_then(|s| { s.connect(dst)?; s.local_addr() }).map(|a| a.ip());
        if let Ok(ip) = ip {
            if !ip.is_loopback() && !ip.is_unspecified() && !v.contains(&ip.to_string()) { v.push(ip.to_string()); }
        }
    }
    v
}

/// WOL용 이 PC의 MAC 주소
pub fn mac() -> String {
    mac_address::get_mac_address().ok().flatten().map_or(String::new(), |m| m.to_string())
}

/// 반환값: 파일/폴더 다운로드를 끝까지 보냈는지
fn handle(s: TcpStream, c: &Cfg) -> io::Result<bool> {
    let mut ch = net::accept(s, &c.psk)?;
    let f = match ch.rx.recv()? {
        (b'Q', d) => net::unpack(d)?,
        _ => return Err(err("요청이 없습니다")),
    };
    let arg = |i: usize| f.get(i).map_or("", String::as_str);
    if arg(0) == "TERM" {
        if !c.allow_term {
            ch.tx.send(b'X', "이 PC는 원격 터미널을 허용하지 않았습니다".as_bytes())?;
            return Ok(false);
        }
        term(ch, arg(1).parse().unwrap_or(80), arg(2).parse().unwrap_or(24), c)?;
        return Ok(false);
    }
    let mut downloaded = false;
    if let Err(e) = run(&mut ch, c, &f, &mut downloaded) {
        let _ = ch.tx.send(b'X', e.to_string().as_bytes());
        return Ok(false); // 실패하거나 끊긴 다운로드는 완료로 치지 않음
    }
    Ok(downloaded)
}

fn run(ch: &mut Chan, c: &Cfg, f: &[String], downloaded: &mut bool) -> io::Result<()> {
    let arg = |i: usize| f.get(i).map_or("", String::as_str);
    let path = || safe(c.root.as_deref(), arg(1)).ok_or_else(|| err("잘못된 경로입니다"));
    let flag = |b: bool| if b { &b"1"[..] } else { &b""[..] };
    match arg(0) {
        "INFO" => ch.tx.blob(&net::pack(&[mac().as_bytes(), flag(c.allow_term), flag(c.auto_quit), flag(c.root.is_none())])),
        "LS" => {
            let mut v: Vec<(bool, String, u64)> = if c.root.is_none() && arg(1).trim_matches('/').is_empty() {
                drives().into_iter().map(|d| (false, d, 0)).collect()
            } else {
                fs::read_dir(path()?)?
                    .flatten()
                    .filter_map(|e| {
                        let m = e.metadata().ok()?;
                        Some((!m.is_dir(), e.file_name().to_string_lossy().into_owned(), m.len()))
                    })
                    .collect()
            };
            v.sort(); // 폴더 먼저, 이름순
            let sizes: Vec<String> = v.iter().map(|x| x.2.to_string()).collect();
            let mut fields: Vec<&[u8]> = Vec::new();
            for (i, (file, name, _)) in v.iter().enumerate() {
                fields.extend([name.as_bytes(), flag(!file), sizes[i].as_bytes()]);
            }
            ch.tx.blob(&net::pack(&fields))
        }
        "GET" => {
            let p = path()?;
            let file = File::open(&p)?;
            let m = file.metadata()?;
            if !m.is_file() { return Err(err("파일이 아닙니다")); }
            ch.tx.send(b'S', &m.len().to_le_bytes())?;
            pump(file, &mut ch.tx)?;
            ch.tx.ok()?;
            *downloaded = true;
            Ok(())
        }
        "ZIP" => {
            let p = path()?;
            if !p.is_dir() { return Err(err("폴더가 아닙니다")); }
            let base = p.file_name().map_or("files".into(), |n| n.to_string_lossy().into_owned());
            // ZIP 헤더 같은 작은 쓰기를 모아 꽉 찬 프레임으로 보냄
            let mut bw = BufWriter::with_capacity(net::DATA_MAX, &mut ch.tx);
            crate::zip::write(&p, &base, &mut bw)?;
            bw.into_inner().map_err(|e| e.into_error())?;
            ch.tx.ok()?;
            *downloaded = true;
            Ok(())
        }
        "PUT" => put(ch, &path()?),
        "MKDIR" => { fs::create_dir_all(path()?)?; ch.tx.ok() }
        "DEL" => {
            let p = path()?;
            // 공유 루트와 드라이브 루트(C:\ 등)는 삭제 금지
            if Some(&p) == c.root.as_ref() || p.parent().is_none() { return Err(err("이 폴더는 삭제할 수 없습니다")); }
            if p.is_dir() { fs::remove_dir_all(&p)? } else { fs::remove_file(&p)? }
            ch.tx.ok()
        }
        "QUIT" => { ch.tx.ok()?; ch.tx.close(); quit() }
        _ => Err(err("알 수 없는 명령입니다")),
    }
}

// .part 에 먼저 쓰고 다 받은 뒤 rename: 전송이 끊겨도 기존 파일이 깨지지 않음
fn put(ch: &mut Chan, fp: &Path) -> io::Result<()> {
    if let Some(d) = fp.parent() { fs::create_dir_all(d)?; }
    let mut tmp = fp.as_os_str().to_owned();
    tmp.push(".part");
    let mut f = BufWriter::with_capacity(BUF, File::create(&tmp)?);
    ch.tx.ok()?; // 받을 준비 됨
    let res = loop {
        match ch.rx.recv() {
            Ok((b'D', d)) => if let Err(e) = f.write_all(d) { break Err(e) },
            Ok((b'E', _)) => break f.flush(),
            Ok(_) => break Err(err("잘못된 데이터")),
            Err(e) => break Err(err(format!("전송이 중간에 끊겼습니다: {e}"))),
        }
    };
    drop(f);
    match res {
        Ok(()) => { fs::rename(&tmp, fp)?; ch.tx.ok() }
        Err(e) => { let _ = fs::remove_file(&tmp); Err(e) }
    }
}

fn term(ch: Chan, cols: u16, rows: u16, c: &Cfg) -> io::Result<()> {
    use portable_pty::{native_pty_system, CommandBuilder, PtySize};
    let size = |cols: u16, rows: u16| PtySize { rows: rows.max(2), cols: cols.max(2), pixel_width: 0, pixel_height: 0 };
    let pair = native_pty_system().openpty(size(cols, rows)).map_err(err)?;
    let mut cmd = CommandBuilder::new_default_prog();
    cmd.env("TERM", "xterm-256color");
    if let Some(r) = c.root.as_ref().filter(|r| r.is_dir()) { cmd.cwd(r); }
    let mut child = pair.slave.spawn_command(cmd).map_err(err)?;
    drop(pair.slave);
    let mut reader = pair.master.try_clone_reader().map_err(err)?;
    let mut writer = pair.master.take_writer().map_err(err)?;
    let Chan { mut tx, mut rx } = ch;
    tx.ok()?;
    let tx = Arc::new(Mutex::new(tx));
    let t1 = tx.clone();
    thread::spawn(move || {
        let mut buf = vec![0u8; 32 * 1024];
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 || t1.lock().unwrap().data(&buf[..n]).is_err() { break; }
        }
    });
    let mut killer = child.clone_killer();
    let t2 = tx.clone();
    // Windows ConPTY는 셸이 끝나도 출력 읽기가 안 끝나서, 프로세스 종료를 따로 감시함
    thread::spawn(move || {
        let _ = child.wait();
        let mut t = t2.lock().unwrap();
        let _ = t.ok();
        t.close();
    });
    loop {
        match rx.recv() {
            Ok((b'D', d)) => if writer.write_all(d).is_err() { break },
            Ok((b'R', d)) if d.len() == 4 => {
                let _ = pair.master.resize(size(u16::from_le_bytes([d[0], d[1]]), u16::from_le_bytes([d[2], d[3]])));
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    let _ = killer.kill();
    tx.lock().unwrap().close();
    Ok(())
}

fn pump(mut r: impl Read, w: &mut Tx) -> io::Result<u64> {
    let mut buf = vec![0u8; BUF];
    let mut n = 0;
    loop {
        match r.read(&mut buf) {
            Ok(0) => return Ok(n),
            Ok(k) => { w.write_all(&buf[..k])?; n += k as u64; }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

fn drives() -> Vec<String> {
    (b'A'..=b'Z').map(|c| format!("{}:", c as char)).filter(|d| Path::new(&format!("{d}\\")).exists()).collect()
}

/// 공유 범위 밖으로 나가는 경로(.., 드라이브 문자, 역슬래시)를 거부.
/// root=None(전체 드라이브)일 때만 첫 조각으로 "C:" 같은 드라이브를 허용.
fn safe(root: Option<&Path>, rel: &str) -> Option<PathBuf> {
    let mut parts = rel.split('/').filter(|p| !p.is_empty() && *p != ".");
    let mut p = match root {
        Some(r) => r.to_path_buf(),
        None => {
            let d = parts.next()?;
            let b = d.as_bytes();
            if b.len() != 2 || !b[0].is_ascii_alphabetic() || b[1] != b':' { return None; }
            PathBuf::from(format!("{d}\\"))
        }
    };
    for part in parts {
        if part == ".." || part.contains(['\\', ':', '\0']) { return None; }
        p.push(part);
    }
    Some(p)
}

#[cfg(test)]
mod t {
    use super::*;
    #[test]
    fn paths() {
        let r = Some(Path::new("/share"));
        assert_eq!(safe(r, "a/b.txt"), Some(Path::new("/share/a/b.txt").to_path_buf()));
        assert_eq!(safe(r, ""), Some(Path::new("/share").to_path_buf()));
        assert!(safe(r, "../etc").is_none());
        assert!(safe(r, "a/../../x").is_none());
        assert!(safe(r, "C:/Windows").is_none());
        assert!(safe(r, "a\\..\\..\\x").is_none());
    }
    #[test]
    fn drive_paths() {
        assert_eq!(safe(None, "C:/Users"), Some(PathBuf::from("C:\\").join("Users")));
        assert!(safe(None, "").is_none());
        assert!(safe(None, "Users").is_none());
        assert!(safe(None, "CC:/x").is_none());
        assert!(safe(None, "C:/../D:").is_none());
    }
    #[test]
    fn ips_never_loopback() {
        assert!(lan_ips().iter().all(|ip| ip != "127.0.0.1" && ip != "0.0.0.0"));
    }
}
