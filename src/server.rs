// HTTP 파일 서버 (의존성 없음). 다른 PC는 브라우저로 접속.
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

const UI: &str = include_str!("ui.html");
const BUF: usize = 1 << 20; // 1MB 복사 버퍼: LAN 대역폭을 채우기에 충분

pub struct Cfg {
    /// None = PC 전체 (Windows: 모든 드라이브)
    pub root: Option<PathBuf>,
    pub key: Option<String>,
}

pub fn serve(l: TcpListener, cfg: Arc<Cfg>, stop: Arc<AtomicBool>) {
    for s in l.incoming() {
        if stop.load(Ordering::Relaxed) { break; }
        if let Ok(s) = s {
            let c = cfg.clone();
            thread::spawn(move || { let _ = handle(s, &c); });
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

/// 접속 주소 목록 (찾은 IP마다 하나씩)
pub fn urls(port: u16, key: Option<&str>) -> Vec<String> {
    let q = key.map_or(String::new(), |k| format!("/?k={}", enc(k)));
    lan_ips().iter().map(|ip| format!("http://{ip}:{port}{q}")).collect()
}

fn handle(s: TcpStream, c: &Cfg) -> io::Result<()> {
    let _ = s.set_nodelay(true);
    let mut w = s.try_clone()?;
    let mut r = BufReader::with_capacity(64 * 1024, s);

    // 헤더는 64KB까지만 읽음
    let (mut line, mut len, mut expect) = (String::new(), 0u64, false);
    {
        let mut h = (&mut r).take(64 * 1024);
        h.read_line(&mut line)?;
        loop {
            let mut x = String::new();
            if h.read_line(&mut x)? == 0 { break; }
            let x = x.trim_end();
            if x.is_empty() { break; }
            if let Some((k, v)) = x.split_once(':') {
                if k.eq_ignore_ascii_case("content-length") { len = v.trim().parse().unwrap_or(0); }
                if k.eq_ignore_ascii_case("expect") { expect = true; }
            }
        }
    }
    let mut it = line.split_whitespace();
    let (method, target) = (it.next().unwrap_or(""), it.next().unwrap_or(""));
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let (mut p, mut k) = (String::new(), String::new());
    for kv in query.split('&') {
        match kv.split_once('=') {
            Some(("p", v)) => p = dec(v),
            Some(("k", v)) => k = dec(v),
            _ => {}
        }
    }
    let authed = c.key.as_deref().map_or(true, |key| key == k);

    let res = match (method, path) {
        ("GET", "/") => send(&mut w, "200 OK", "text/html; charset=utf-8", UI.as_bytes()),
        _ if !authed => send(&mut w, "403 Forbidden", "text/plain; charset=utf-8", "접속 키가 필요합니다".as_bytes()),
        ("GET", "/api/ls") => ls(&mut w, c, &p),
        ("POST", "/api/mkdir") => match safe(c.root.as_deref(), &p) {
            Some(d) => fs::create_dir_all(d).and_then(|_| send(&mut w, "200 OK", "text/plain", b"ok")),
            None => bad(&mut w),
        },
        ("GET", f) if f.starts_with("/zip/") => match safe(c.root.as_deref(), &dec(&f[5..])) {
            Some(d) if d.is_dir() => zip_dir(&mut w, &d),
            _ => bad(&mut w),
        },
        (m, f) if f.starts_with("/f/") => match safe(c.root.as_deref(), &dec(&f[3..])) {
            None => bad(&mut w),
            Some(fp) => match m {
                "GET" => get(&mut w, &fp),
                "PUT" => {
                    if expect { w.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?; }
                    put(&mut r, &fp, len).and_then(|_| send(&mut w, "200 OK", "text/plain", b"ok"))
                }
                // 공유 루트와 드라이브 루트(C:\ 등)는 삭제 금지
                "DELETE" if Some(&fp) != c.root.as_ref() && fp.parent().is_some() => {
                    if fp.is_dir() { fs::remove_dir_all(&fp) } else { fs::remove_file(&fp) }
                        .and_then(|_| send(&mut w, "200 OK", "text/plain", b"ok"))
                }
                _ => bad(&mut w),
            },
        },
        _ => send(&mut w, "404 Not Found", "text/plain", b"not found"),
    };
    if let Err(e) = res {
        let _ = send(&mut w, "500 Internal Server Error", "text/plain; charset=utf-8", e.to_string().as_bytes());
    }
    Ok(())
}

fn ls(w: &mut TcpStream, c: &Cfg, rel: &str) -> io::Result<()> {
    let mut v: Vec<(bool, String, u64)> = if c.root.is_none() && rel.trim_matches('/').is_empty() {
        drives().into_iter().map(|d| (false, d, 0)).collect()
    } else {
        let Some(dir) = safe(c.root.as_deref(), rel) else { return bad(w) };
        fs::read_dir(dir)?
            .flatten()
            .filter_map(|e| {
                let m = e.metadata().ok()?;
                Some((!m.is_dir(), e.file_name().to_string_lossy().into_owned(), m.len()))
            })
            .collect()
    };
    v.sort(); // 폴더 먼저, 이름순
    let items: Vec<String> = v.iter()
        .map(|(f, n, s)| format!("{{\"n\":\"{}\",\"d\":{},\"s\":{}}}", json(n), !f, s))
        .collect();
    send(w, "200 OK", "application/json", format!("[{}]", items.join(",")).as_bytes())
}

fn drives() -> Vec<String> {
    (b'A'..=b'Z').map(|c| format!("{}:", c as char)).filter(|d| Path::new(&format!("{d}\\")).exists()).collect()
}

/// 폴더를 ZIP으로 바로 스트리밍. 전체 크기를 미리 알 수 없어 chunked 전송:
/// 중간에 끊기면 마지막 0 청크가 없어서 브라우저가 실패로 처리함 (깨진 ZIP이 완료로 보이지 않음)
fn zip_dir(w: &mut TcpStream, d: &Path) -> io::Result<()> {
    w.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/zip\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n")?;
    let base = d.file_name().map_or("files".into(), |n| n.to_string_lossy().into_owned());
    let mut bw = io::BufWriter::with_capacity(BUF, Chunked(w));
    crate::zip::write(d, &base, &mut bw)?;
    drop(bw.into_inner().map_err(|e| e.into_error())?);
    w.write_all(b"0\r\n\r\n")
}

struct Chunked<'a>(&'a mut TcpStream);
impl Write for Chunked<'_> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        if b.is_empty() { return Ok(0); }
        write!(self.0, "{:x}\r\n", b.len())?;
        self.0.write_all(b)?;
        self.0.write_all(b"\r\n")?;
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> { self.0.flush() }
}

fn get(w: &mut TcpStream, fp: &Path) -> io::Result<()> {
    if !fp.is_file() { return send(w, "404 Not Found", "text/plain", b"not found"); }
    let f = File::open(fp)?;
    let n = f.metadata()?.len();
    write!(w, "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {n}\r\nConnection: close\r\n\r\n")?;
    pump(f, w).map(|_| ())
}

// .part 에 먼저 쓰고 다 받은 뒤 rename: 전송이 끊겨도 기존 파일이 깨지지 않음
fn put(r: &mut impl Read, fp: &Path, len: u64) -> io::Result<()> {
    if let Some(d) = fp.parent() { fs::create_dir_all(d)?; }
    let mut tmp = fp.as_os_str().to_owned();
    tmp.push(".part");
    let got = pump(r.take(len), &mut File::create(&tmp)?);
    match got {
        Ok(n) if n == len => fs::rename(&tmp, fp),
        Ok(_) => { let _ = fs::remove_file(&tmp); Err(io::Error::new(io::ErrorKind::UnexpectedEof, "전송이 중간에 끊겼습니다")) }
        Err(e) => { let _ = fs::remove_file(&tmp); Err(e) }
    }
}

fn pump(mut r: impl Read, w: &mut impl Write) -> io::Result<u64> {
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

fn send(w: &mut TcpStream, st: &str, ct: &str, body: &[u8]) -> io::Result<()> {
    write!(w, "HTTP/1.1 {st}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len())?;
    w.write_all(body)
}

fn bad(w: &mut TcpStream) -> io::Result<()> {
    send(w, "400 Bad Request", "text/plain", b"bad path")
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

fn dec(s: &str) -> String {
    let b = s.as_bytes();
    let mut o = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            if let Some(v) = b.get(i + 1..i + 3).and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok()) {
                o.push(v);
                i += 3;
                continue;
            }
        }
        o.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&o).into_owned()
}

fn enc(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

fn json(s: &str) -> String {
    s.chars().map(|c| match c {
        '"' => "\\\"".into(),
        '\\' => "\\\\".into(),
        c if (c as u32) < 0x20 => format!("\\u{:04x}", c as u32),
        c => c.to_string(),
    }).collect()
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
    #[test]
    fn codec() {
        assert_eq!(dec("%ED%95%9C%EA%B8%80%20a.txt"), "한글 a.txt");
        assert_eq!(dec("100%"), "100%");
        assert_eq!(dec(&enc("키 &=?")), "키 &=?");
        assert_eq!(json("a\"b\\\n"), "a\\\"b\\\\\\u000a");
    }
}
