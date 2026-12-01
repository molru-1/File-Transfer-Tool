// 접속하는 쪽: 요청마다 새 암호화 연결을 열어 서버 명령을 실행.
use crate::net::{self, err, Chan};
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::net::{Ipv4Addr, UdpSocket};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

pub struct Item { pub name: String, pub dir: bool, pub size: u64 }
pub struct Info { pub mac: String, pub term: bool, pub auto_quit: bool, pub drives: bool }

#[derive(Default)]
pub struct Progress { pub done: AtomicU64, pub total: AtomicU64 }

#[derive(Clone)]
pub struct Peer { pub addr: String, pub key: String }

impl Peer {
    fn req(&self, f: &[&str]) -> io::Result<Chan> {
        let mut ch = net::connect(&self.addr, &self.key)?;
        let v: Vec<&[u8]> = f.iter().map(|s| s.as_bytes()).collect();
        ch.tx.send(b'Q', &net::pack(&v))?;
        Ok(ch)
    }

    pub fn info(&self) -> io::Result<Info> {
        let f = net::unpack(&self.req(&["INFO"])?.rx.blob()?)?;
        let g = |i: usize| f.get(i).cloned().unwrap_or_default();
        Ok(Info { mac: g(0), term: !g(1).is_empty(), auto_quit: !g(2).is_empty(), drives: !g(3).is_empty() })
    }

    pub fn ls(&self, path: &str) -> io::Result<Vec<Item>> {
        let f = net::unpack(&self.req(&["LS", path])?.rx.blob()?)?;
        Ok(f.chunks_exact(3).map(|x| Item { name: x[0].clone(), dir: !x[1].is_empty(), size: x[2].parse().unwrap_or(0) }).collect())
    }

    pub fn mkdir(&self, path: &str) -> io::Result<()> { self.req(&["MKDIR", path])?.rx.ok() }
    pub fn del(&self, path: &str) -> io::Result<()> { self.req(&["DEL", path])?.rx.ok() }
    pub fn quit(&self) -> io::Result<()> { self.req(&["QUIT"])?.rx.ok() }

    /// 원격 터미널 시작. 성공하면 양방향 채널을 돌려줌.
    pub fn term(&self, cols: u16, rows: u16) -> io::Result<Chan> {
        let mut ch = self.req(&["TERM", &cols.to_string(), &rows.to_string()])?;
        ch.rx.ok()?;
        Ok(ch)
    }

    pub fn get(&self, remote: &str, dest: &Path, p: &Progress) -> io::Result<()> {
        recv_to(&mut self.req(&["GET", remote])?, dest, p)
    }

    /// 폴더를 ZIP 하나로 받음
    pub fn zip(&self, remote: &str, dest: &Path, p: &Progress) -> io::Result<()> {
        recv_to(&mut self.req(&["ZIP", remote])?, dest, p)
    }

    /// 파일 하나 올리기. 진행률의 total은 호출하는 쪽이 정함 (폴더 올리기 합산용).
    pub fn put(&self, local: &Path, remote: &str, p: &Progress) -> io::Result<()> {
        let mut file = File::open(local)?;
        let mut ch = self.req(&["PUT", remote])?;
        ch.rx.ok()?; // 서버가 받을 준비 됨
        let mut buf = vec![0u8; 1 << 20];
        let sent = (|| -> io::Result<()> {
            loop {
                let n = file.read(&mut buf)?;
                if n == 0 { break; }
                ch.tx.data(&buf[..n])?;
                p.done.fetch_add(n as u64, Ordering::Relaxed);
            }
            ch.tx.ok()
        })();
        // 보내다 끊겼어도 서버가 보낸 이유(디스크 부족 등)를 먼저 보여줌
        match (sent, ch.rx.ok()) {
            (_, Err(e)) => Err(e),
            (Err(e), Ok(())) => Err(e),
            (Ok(()), Ok(())) => Ok(()),
        }
    }

    /// 폴더를 통째로 올림 (빈 폴더 포함)
    pub fn put_dir(&self, local: &Path, remote: &str, p: &Progress) -> io::Result<()> {
        let mut files = Vec::new();
        let mut dirs = vec![(local.to_path_buf(), remote.to_string())];
        let mut i = 0;
        while i < dirs.len() {
            let (d, r) = dirs[i].clone();
            for e in fs::read_dir(&d)?.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                let ft = e.file_type()?;
                if ft.is_dir() { dirs.push((e.path(), format!("{r}/{name}"))); }
                else if ft.is_file() { files.push((e.path(), format!("{r}/{name}"), e.metadata()?.len())); }
            }
            i += 1;
        }
        p.total.store(files.iter().map(|f| f.2).sum(), Ordering::Relaxed);
        for (_, r) in &dirs { self.mkdir(r)?; }
        for (l, r, _) in &files { self.put(l, r, p)?; }
        Ok(())
    }
}

// .part 에 받은 뒤 이름을 바꿈: 끊기면 반쯤 받은 파일이 완성본처럼 남지 않음
fn recv_to(ch: &mut Chan, dest: &Path, p: &Progress) -> io::Result<()> {
    let mut tmp = dest.as_os_str().to_owned();
    tmp.push(".part");
    let mut f = BufWriter::with_capacity(1 << 20, File::create(&tmp)?);
    let res = loop {
        match ch.rx.recv() {
            Ok((b'S', d)) if d.len() == 8 => p.total.store(u64::from_le_bytes(d.try_into().unwrap()), Ordering::Relaxed),
            Ok((b'D', d)) => {
                if let Err(e) = f.write_all(d) { break Err(e); }
                p.done.fetch_add(d.len() as u64, Ordering::Relaxed);
            }
            Ok((b'E', _)) => break f.flush(),
            Ok((b'X', m)) => break Err(err(String::from_utf8_lossy(m))),
            Ok(_) => break Err(err("잘못된 응답")),
            Err(e) => break Err(e),
        }
    };
    drop(f);
    match res {
        Ok(()) => fs::rename(&tmp, dest),
        Err(e) => { let _ = fs::remove_file(&tmp); Err(e) }
    }
}

/// Wake-on-LAN 매직 패킷 (FF×6 + MAC×16)을 이 PC가 연결된 망에 브로드캐스트
pub fn wake(mac: &str) -> io::Result<()> {
    let pkt = magic(mac).ok_or_else(|| err("MAC 주소 형식이 올바르지 않습니다 (예: AA:BB:CC:DD:EE:FF)"))?;
    let s = UdpSocket::bind("0.0.0.0:0")?;
    s.set_broadcast(true)?;
    for port in [9, 7] { s.send_to(&pkt, (Ipv4Addr::BROADCAST, port))?; }
    // shortcut: 서브넷을 /24로 가정한 브로드캐스트도 보냄, 다른 서브넷 크기면 255.255.255.255에만 의존
    for ip in crate::server::lan_ips() {
        if let Ok(v4) = ip.parse::<Ipv4Addr>() {
            let o = v4.octets();
            let _ = s.send_to(&pkt, (Ipv4Addr::new(o[0], o[1], o[2], 255), 9));
        }
    }
    Ok(())
}

fn magic(mac: &str) -> Option<Vec<u8>> {
    let hex: String = mac.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if hex.len() != 12 || mac.chars().any(|c| !c.is_ascii_hexdigit() && !":-. ".contains(c)) { return None; }
    let m: Vec<u8> = (0..6).map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap()).collect();
    let mut p = vec![0xFF; 6];
    for _ in 0..16 { p.extend_from_slice(&m); }
    Some(p)
}

#[cfg(test)]
mod t {
    use super::*;
    use crate::server::{serve, Cfg};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    #[test]
    fn magic_packet() {
        let p = magic("aa:bb:cc:dd:ee:ff").unwrap();
        assert_eq!(p.len(), 102);
        assert_eq!(&p[..6], &[0xFF; 6]);
        assert_eq!(&p[96..], &[0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);
        assert_eq!(magic("AA-BB-CC-DD-EE-FF"), Some(p));
        assert!(magic("AA:BB:CC").is_none());
        assert!(magic("GG:BB:CC:DD:EE:FF").is_none());
    }

    /// 암호화 전송 속도 측정: cargo test --release -- --ignored speed --nocapture
    #[test]
    #[ignore]
    fn speed() {
        let dir = std::env::temp_dir().join(format!("lanshare-speed-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let data: Vec<u8> = (0..1u64 << 30).map(|i| (i * 2654435761 >> 13) as u8).collect();
        fs::write(dir.join("big.bin"), &data).unwrap();
        let key = net::new_key();
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        let cfg = Arc::new(Cfg { root: Some(dir.clone()), psk: net::psk(&key).unwrap(), auto_quit: false, allow_term: false });
        std::thread::spawn(move || serve(l, cfg, Arc::new(AtomicBool::new(false))));
        let peer = Peer { addr, key };
        let t = std::time::Instant::now();
        peer.get("big.bin", &dir.join("down.bin"), &Progress::default()).unwrap();
        let down = 1024.0 / t.elapsed().as_secs_f64();
        let p = Progress::default();
        let t = std::time::Instant::now();
        peer.put(&dir.join("down.bin"), "up.bin", &p).unwrap();
        let up = 1024.0 / t.elapsed().as_secs_f64();
        assert_eq!(fs::read(dir.join("up.bin")).unwrap(), data);
        println!("암호화 다운로드 {down:.0} MB/s, 업로드 {up:.0} MB/s");
        let _ = fs::remove_dir_all(&dir);
    }

    /// 서버를 띄워 실제 암호화 연결로 전 기능을 확인
    #[test]
    fn end_to_end() {
        let dir = std::env::temp_dir().join(format!("lanshare-e2e-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (share, local) = (dir.join("share"), dir.join("local"));
        fs::create_dir_all(share.join("한글 폴더")).unwrap();
        fs::create_dir_all(local.join("up/empty")).unwrap();
        let big: Vec<u8> = (0..3_000_000u32).map(|i| (i * 31 % 251) as u8).collect();
        fs::write(share.join("한글 폴더/big.bin"), &big).unwrap();
        fs::write(local.join("up/a.txt"), b"hello").unwrap();

        let key = net::new_key();
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        let cfg = Arc::new(Cfg { root: Some(share.clone()), psk: net::psk(&key).unwrap(), auto_quit: false, allow_term: false });
        std::thread::spawn(move || serve(l, cfg, Arc::new(AtomicBool::new(false))));
        let peer = Peer { addr: addr.clone(), key };

        assert!(!peer.info().unwrap().term);
        let ls = peer.ls("").unwrap();
        assert_eq!((ls[0].name.as_str(), ls[0].dir), ("한글 폴더", true));

        let p = Progress::default();
        peer.get("한글 폴더/big.bin", &local.join("big.bin"), &p).unwrap();
        assert_eq!(fs::read(local.join("big.bin")).unwrap(), big);
        assert_eq!(p.total.load(Ordering::Relaxed), big.len() as u64);

        peer.zip("한글 폴더", &local.join("f.zip"), &Progress::default()).unwrap();
        assert!(fs::metadata(local.join("f.zip")).unwrap().len() > big.len() as u64);

        peer.put_dir(&local.join("up"), "up", &Progress::default()).unwrap();
        assert_eq!(fs::read(share.join("up/a.txt")).unwrap(), b"hello");
        assert!(share.join("up/empty").is_dir());

        assert!(peer.get("../../etc/passwd", &local.join("x"), &Progress::default()).is_err());
        assert!(!local.join("x.part").exists());
        assert!(peer.del("").is_err(), "공유 루트 삭제는 거부");
        assert!(peer.term(80, 24).is_err(), "터미널 미허용");
        peer.del("up").unwrap();
        assert!(!share.join("up").exists());

        let wrong = Peer { addr, key: net::new_key() };
        assert!(wrong.ls("").is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
