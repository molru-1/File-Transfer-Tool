// 암호화 채널: Noise_NNpsk0 (WireGuard와 같은 X25519 + ChaCha20-Poly1305).
// 공유 키(PSK)를 모르면 핸드셰이크 첫 메시지에서 끊기고, 모든 데이터는 암호화·변조 검증됨.
// 프레임: [u16 BE 길이][암호문], 평문의 첫 바이트는 종류 태그.
use blake2::{Blake2s256, Digest};
use snow::{Builder, StatelessTransportState};
use std::io::{self, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

const PATTERN: &str = "Noise_NNpsk0_25519_ChaChaPoly_BLAKE2s";
const PROLOGUE: &[u8] = b"lanshare v2";
const MAXMSG: usize = 65535;
/// 프레임 하나에 담을 수 있는 데이터 (암호 태그 16 + 종류 태그 1 제외)
pub const DATA_MAX: usize = MAXMSG - 16 - 1;

pub fn err(e: impl std::fmt::Display) -> io::Error { io::Error::other(e.to_string()) }

pub struct Tx { w: TcpStream, t: Arc<StatelessTransportState>, n: u64, plain: Vec<u8>, buf: Vec<u8> }
pub struct Rx { r: BufReader<TcpStream>, t: Arc<StatelessTransportState>, n: u64, cbuf: Vec<u8>, plain: Vec<u8> }
pub struct Chan { pub tx: Tx, pub rx: Rx }

impl Tx {
    pub fn send(&mut self, tag: u8, data: &[u8]) -> io::Result<()> {
        debug_assert!(data.len() <= DATA_MAX);
        self.plain.clear();
        self.plain.push(tag);
        self.plain.extend_from_slice(data);
        self.buf.resize(2 + MAXMSG, 0);
        let n = self.t.write_message(self.n, &self.plain, &mut self.buf[2..]).map_err(err)?;
        self.n += 1;
        self.buf[..2].copy_from_slice(&(n as u16).to_be_bytes());
        self.w.write_all(&self.buf[..2 + n])
    }
    /// 큰 데이터를 'D' 프레임 여러 개로 나눠 보냄
    pub fn data(&mut self, d: &[u8]) -> io::Result<()> {
        for c in d.chunks(DATA_MAX) { self.send(b'D', c)?; }
        Ok(())
    }
    pub fn ok(&mut self) -> io::Result<()> { self.send(b'E', &[]) }
    /// 데이터 묶음 전체를 D… E 로 보냄
    pub fn blob(&mut self, d: &[u8]) -> io::Result<()> { self.data(d)?; self.ok() }
    pub fn close(&self) { let _ = self.w.shutdown(Shutdown::Both); }
}

/// Write로 쓴 내용을 'D' 프레임으로 보냄 (ZIP·파일 스트리밍용)
impl Write for Tx {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        let n = b.len().min(DATA_MAX);
        if n > 0 { self.send(b'D', &b[..n])?; }
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> { self.w.flush() }
}

impl Rx {
    pub fn recv(&mut self) -> io::Result<(u8, &[u8])> {
        let mut l = [0u8; 2];
        self.r.read_exact(&mut l)?;
        let len = u16::from_be_bytes(l) as usize;
        self.cbuf.resize(len, 0);
        self.r.read_exact(&mut self.cbuf)?;
        self.plain.resize(MAXMSG, 0);
        // 받는 쪽도 자기 카운터를 nonce로 써서 재전송·순서 바꾸기 공격을 막음
        let n = self.t.read_message(self.n, &self.cbuf, &mut self.plain).map_err(|_| err("데이터 변조 감지 또는 키 불일치"))?;
        self.n += 1;
        if n == 0 { return Err(err("빈 프레임")); }
        Ok((self.plain[0], &self.plain[1..n]))
    }
    /// 'E'(완료)까지 받은 D 데이터를 모음. 'X'면 상대가 보낸 오류.
    pub fn blob(&mut self) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        loop {
            match self.recv()? {
                (b'D', d) => out.extend_from_slice(d),
                (b'E', _) => return Ok(out),
                (b'X', m) => return Err(err(String::from_utf8_lossy(m))),
                _ => return Err(err("알 수 없는 응답")),
            }
        }
    }
    /// 'E'만 기다림 (단순 명령의 성공 응답)
    pub fn ok(&mut self) -> io::Result<()> { self.blob().map(|_| ()) }
}

fn write_frame(s: &mut TcpStream, d: &[u8]) -> io::Result<()> {
    let mut f = (d.len() as u16).to_be_bytes().to_vec();
    f.extend_from_slice(d);
    s.write_all(&f)
}
fn read_frame(s: &mut TcpStream) -> io::Result<Vec<u8>> {
    let mut l = [0u8; 2];
    s.read_exact(&mut l)?;
    let mut d = vec![0u8; u16::from_be_bytes(l) as usize];
    s.read_exact(&mut d)?;
    Ok(d)
}

fn finish(s: TcpStream, hs: snow::HandshakeState) -> io::Result<Chan> {
    s.set_read_timeout(None)?;
    let t = Arc::new(hs.into_stateless_transport_mode().map_err(err)?);
    // initiator/responder 모두 송신·수신 카운터가 0부터 시작
    let tx = Tx { w: s.try_clone()?, t: t.clone(), n: 0, plain: Vec::with_capacity(MAXMSG), buf: Vec::new() };
    let rx = Rx { r: BufReader::with_capacity(256 * 1024, s), t, n: 0, cbuf: Vec::new(), plain: Vec::new() };
    Ok(Chan { tx, rx })
}

fn builder<'a>(psk: &'a [u8; 32]) -> io::Result<Builder<'a>> {
    Builder::new(PATTERN.parse().map_err(err)?).prologue(PROLOGUE).map_err(err)?.psk(0, psk).map_err(err)
}

pub fn connect(addr: &str, key: &str) -> io::Result<Chan> {
    let psk = psk(key).ok_or_else(|| err("보안 키 형식이 올바르지 않습니다"))?;
    let sa = addr.to_socket_addrs().map_err(|_| err("주소를 찾을 수 없습니다"))?.next().ok_or_else(|| err("주소를 찾을 수 없습니다"))?;
    let mut s = TcpStream::connect_timeout(&sa, Duration::from_secs(5))?;
    s.set_nodelay(true)?;
    s.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut hs = builder(&psk)?.build_initiator().map_err(err)?;
    let mut buf = vec![0u8; MAXMSG];
    let n = hs.write_message(&[], &mut buf).map_err(err)?;
    write_frame(&mut s, &buf[..n])?;
    let m = read_frame(&mut s).map_err(|_| err("보안 키가 맞지 않거나 상대가 연결을 거부했습니다"))?;
    hs.read_message(&m, &mut buf).map_err(|_| err("보안 키가 맞지 않습니다"))?;
    finish(s, hs)
}

pub fn accept(mut s: TcpStream, psk: &[u8; 32]) -> io::Result<Chan> {
    s.set_nodelay(true)?;
    s.set_read_timeout(Some(Duration::from_secs(10)))?; // 핸드셰이크를 안 하고 붙잡고 있는 연결 차단
    let mut hs = builder(psk)?.build_responder().map_err(err)?;
    let mut buf = vec![0u8; MAXMSG];
    let m = read_frame(&mut s)?;
    hs.read_message(&m, &mut buf).map_err(|_| err("키 불일치"))?; // 키가 틀리면 여기서 끊김
    let n = hs.write_message(&[], &mut buf).map_err(err)?;
    write_frame(&mut s, &buf[..n])?;
    finish(s, hs)
}

/// 보안 키: 120비트 난수를 읽기 쉬운 Crockford base32로 (예: ABCD-EFGH-…)
pub fn new_key() -> String {
    const A: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let mut b = [0u8; 15];
    getrandom::getrandom(&mut b).expect("OS 난수 생성 실패");
    let bits: String = b.iter().map(|x| format!("{x:08b}")).collect();
    let chars: Vec<char> = bits.as_bytes().chunks(5).map(|c| A[usize::from_str_radix(std::str::from_utf8(c).unwrap(), 2).unwrap()] as char).collect();
    chars.chunks(4).map(|c| c.iter().collect::<String>()).collect::<Vec<_>>().join("-")
}

fn norm(key: &str) -> String {
    key.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_uppercase()).collect()
}

/// 키 문자열 → 32바이트 PSK. 짧은 키는 거부 (무차별 대입 방지)
pub fn psk(key: &str) -> Option<[u8; 32]> {
    let k = norm(key);
    if k.len() < 20 { return None; }
    let mut h = Blake2s256::new();
    h.update(b"lanshare-psk-v2:");
    h.update(k.as_bytes());
    Some(h.finalize().into())
}

/// 필드 묶음 인코딩: [u32 길이][바이트]…
pub fn pack(f: &[&[u8]]) -> Vec<u8> {
    let mut v = Vec::new();
    for x in f { v.extend_from_slice(&(x.len() as u32).to_le_bytes()); v.extend_from_slice(x); }
    v
}
pub fn unpack(mut b: &[u8]) -> io::Result<Vec<String>> {
    let mut v = Vec::new();
    while !b.is_empty() {
        if b.len() < 4 { return Err(err("잘못된 메시지")); }
        let n = u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize;
        let x = b.get(4..4 + n).ok_or_else(|| err("잘못된 메시지"))?;
        v.push(String::from_utf8_lossy(x).into_owned());
        b = &b[4 + n..];
    }
    Ok(v)
}

#[cfg(test)]
mod t {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn keys() {
        let k = new_key();
        assert_eq!(k.len(), 29, "{k}"); // 24글자 + 하이픈 5개
        assert_ne!(k, new_key());
        assert!(psk(&k).is_some());
        assert_eq!(psk(&k), psk(&k.to_lowercase().replace('-', " ")));
        assert!(psk("123456").is_none());
    }

    #[test]
    fn pack_roundtrip() {
        let p = pack(&[b"LS", "한글/폴더".as_bytes(), b""]);
        assert_eq!(unpack(&p).unwrap(), vec!["LS", "한글/폴더", ""]);
        assert!(unpack(&p[..p.len() - 3]).is_err());
    }

    #[test]
    fn channel() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        let key = new_key();
        let p = psk(&key).unwrap();
        let srv = std::thread::spawn(move || {
            let mut c = accept(l.accept().unwrap().0, &p).unwrap();
            let got = c.rx.blob().unwrap();
            c.tx.blob(&got).unwrap(); // 그대로 돌려줌
            // 두 번째 연결: 틀린 키
            assert!(accept(l.accept().unwrap().0, &p).is_err());
        });
        let mut c = connect(&addr, &key).unwrap();
        let big: Vec<u8> = (0..300_000u32).map(|i| i as u8).collect();
        c.tx.blob(&big).unwrap();
        assert_eq!(c.rx.blob().unwrap(), big);
        assert!(connect(&addr, &new_key()).is_err());
        srv.join().unwrap();
    }
}
