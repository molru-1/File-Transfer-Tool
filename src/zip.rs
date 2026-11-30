// 폴더를 무압축(STORE) ZIP으로 스트리밍. 압축하지 않는 이유: LAN에선 압축 CPU가 병목이 됨.
// 임시 파일 없이 읽는 즉시 전송하고, 4GB 넘는 파일·65535개 넘는 항목은 ZIP64로 처리.
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

const BUF: usize = 1 << 20;
const MAX32: u64 = 0xFFFF_FFFF;
const FLAGS: u16 = 0x0808; // bit3: 크기/CRC는 데이터 뒤에, bit11: 파일명 UTF-8

struct Entry { name: String, crc: u32, size: u64, off: u64, time: u16, date: u16, dir: bool, z64: bool }

/// 쓴 바이트 수를 세서 각 항목의 오프셋을 알아냄
struct Count<W> { w: W, n: u64 }
impl<W: Write> Write for Count<W> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> { let k = self.w.write(b)?; self.n += k as u64; Ok(k) }
    fn flush(&mut self) -> io::Result<()> { self.w.flush() }
}

pub fn write(dir: &Path, base: &str, w: impl Write) -> io::Result<()> {
    let mut w = Count { w, n: 0 };
    let mut buf = vec![0u8; BUF]; // 파일마다 새로 만들면 작은 파일 수만 개일 때 매우 느려짐
    let (mut ents, mut skipped) = (Vec::new(), Vec::new());
    let mut stack = vec![(dir.to_path_buf(), base.to_string())];
    while let Some((d, prefix)) = stack.pop() {
        let rd = match fs::read_dir(&d) {
            Ok(r) => r,
            Err(e) => { skipped.push(format!("{prefix}/ ({e})")); continue; }
        };
        let mut empty = true;
        for e in rd.flatten() {
            empty = false;
            let name = format!("{prefix}/{}", e.file_name().to_string_lossy());
            let m = match fs::metadata(e.path()) {
                Ok(m) => m,
                Err(err) => { skipped.push(format!("{name} ({err})")); continue; }
            };
            if m.is_dir() {
                // 링크된 폴더는 무한 루프가 될 수 있어 건너뜀
                if e.file_type().map_or(true, |t| t.is_symlink()) { skipped.push(format!("{name}/ (링크된 폴더)")); continue; }
                stack.push((e.path(), name));
            } else {
                match File::open(e.path()) {
                    Ok(f) => ents.push(add(&mut w, &mut buf, name, f, m.len(), m.modified().ok(), false)?),
                    Err(err) => skipped.push(format!("{name} ({err})")),
                }
            }
        }
        if empty { ents.push(add(&mut w, &mut buf, format!("{prefix}/"), io::empty(), 0, None, true)?); }
    }
    // 못 읽은 파일을 조용히 빠뜨리지 않도록 목록을 ZIP 안에 남김
    if !skipped.is_empty() {
        let txt = format!("읽을 수 없어 빠진 항목:\r\n{}\r\n", skipped.join("\r\n"));
        ents.push(add(&mut w, &mut buf, format!("{base}/_빠진_파일_목록.txt"), txt.as_bytes(), txt.len() as u64, None, false)?);
    }
    finish(&mut w, &ents)?;
    w.flush()
}

fn add(w: &mut Count<impl Write>, buf: &mut [u8], name: String, mut r: impl Read, hint: u64, mtime: Option<SystemTime>, dir: bool) -> io::Result<Entry> {
    let (off, z64) = (w.n, hint >= MAX32);
    let (time, date) = dos_time(mtime.unwrap_or_else(SystemTime::now));
    let mut h = Vec::with_capacity(64 + name.len());
    p32(&mut h, 0x0403_4b50);
    p16(&mut h, if z64 { 45 } else { 20 });
    p16(&mut h, FLAGS);
    p16(&mut h, 0); // STORE
    p16(&mut h, time);
    p16(&mut h, date);
    p32(&mut h, 0);
    let sz = if z64 { MAX32 as u32 } else { 0 };
    p32(&mut h, sz);
    p32(&mut h, sz);
    p16(&mut h, name.len() as u16);
    p16(&mut h, if z64 { 20 } else { 0 });
    h.extend_from_slice(name.as_bytes());
    if z64 { p16(&mut h, 1); p16(&mut h, 16); p64(&mut h, 0); p64(&mut h, 0); }
    w.write_all(&h)?;

    let t = tables();
    let (mut crc, mut size) = (!0u32, 0u64);
    loop {
        let k = match r.read(buf) {
            Ok(0) => break,
            Ok(k) => k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        crc = crc_update(t, crc, &buf[..k]);
        w.write_all(&buf[..k])?;
        size += k as u64;
    }
    let crc = !crc;
    if !z64 && size >= MAX32 { return Err(io::Error::other(format!("{name}: 전송 중 파일이 4GB 넘게 커졌습니다"))); }

    let mut d = Vec::with_capacity(24);
    p32(&mut d, 0x0807_4b50);
    p32(&mut d, crc);
    if z64 { p64(&mut d, size); p64(&mut d, size); } else { p32(&mut d, size as u32); p32(&mut d, size as u32); }
    w.write_all(&d)?;
    Ok(Entry { name, crc, size, off, time, date, dir, z64 })
}

fn finish(w: &mut Count<impl Write>, ents: &[Entry]) -> io::Result<()> {
    let cd_start = w.n;
    for e in ents {
        let (big_size, big_off) = (e.z64 || e.size >= MAX32, e.off >= MAX32);
        let mut x = Vec::new(); // ZIP64 추가 필드: 32비트에 안 들어가는 값만
        if big_size { p64(&mut x, e.size); p64(&mut x, e.size); }
        if big_off { p64(&mut x, e.off); }
        let mut h = Vec::with_capacity(80 + e.name.len());
        p32(&mut h, 0x0201_4b50);
        p16(&mut h, 45);
        p16(&mut h, if x.is_empty() { 20 } else { 45 });
        p16(&mut h, FLAGS);
        p16(&mut h, 0);
        p16(&mut h, e.time);
        p16(&mut h, e.date);
        p32(&mut h, e.crc);
        let sz = if big_size { MAX32 as u32 } else { e.size as u32 };
        p32(&mut h, sz);
        p32(&mut h, sz);
        p16(&mut h, e.name.len() as u16);
        p16(&mut h, if x.is_empty() { 0 } else { x.len() as u16 + 4 });
        p16(&mut h, 0);
        p16(&mut h, 0);
        p16(&mut h, 0);
        p32(&mut h, if e.dir { 0x10 } else { 0 }); // MS-DOS 폴더 속성
        p32(&mut h, if big_off { MAX32 as u32 } else { e.off as u32 });
        h.extend_from_slice(e.name.as_bytes());
        if !x.is_empty() { p16(&mut h, 1); p16(&mut h, x.len() as u16); h.extend_from_slice(&x); }
        w.write_all(&h)?;
    }
    let (n, cd_size) = (ents.len() as u64, w.n - cd_start);
    let mut h = Vec::new();
    let z64 = n >= 0xFFFF || cd_start >= MAX32 || cd_size >= MAX32;
    if z64 {
        let rec = w.n;
        p32(&mut h, 0x0606_4b50);
        p64(&mut h, 44);
        p16(&mut h, 45);
        p16(&mut h, 45);
        p32(&mut h, 0);
        p32(&mut h, 0);
        p64(&mut h, n);
        p64(&mut h, n);
        p64(&mut h, cd_size);
        p64(&mut h, cd_start);
        p32(&mut h, 0x0706_4b50);
        p32(&mut h, 0);
        p64(&mut h, rec);
        p32(&mut h, 1);
    }
    p32(&mut h, 0x0605_4b50);
    p16(&mut h, 0);
    p16(&mut h, 0);
    let n16 = if z64 { 0xFFFF } else { n as u16 };
    p16(&mut h, n16);
    p16(&mut h, n16);
    p32(&mut h, if z64 { MAX32 as u32 } else { cd_size as u32 });
    p32(&mut h, if z64 { MAX32 as u32 } else { cd_start as u32 });
    p16(&mut h, 0);
    w.write_all(&h)
}

fn p16(v: &mut Vec<u8>, x: u16) { v.extend_from_slice(&x.to_le_bytes()); }
fn p32(v: &mut Vec<u8>, x: u32) { v.extend_from_slice(&x.to_le_bytes()); }
fn p64(v: &mut Vec<u8>, x: u64) { v.extend_from_slice(&x.to_le_bytes()); }

/// ZIP의 MS-DOS 날짜/시간. shortcut: UTC 기준이라 시간대만큼 차이남, 정확한 현지 시각이 필요하면 OS 시간대 API 사용
fn dos_time(t: SystemTime) -> (u16, u16) {
    let s = t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()) as i64;
    let (days, sec) = (s.div_euclid(86400), s.rem_euclid(86400));
    // 날짜 변환: Howard Hinnant의 civil_from_days
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    if y < 1980 { return (0, (1 << 5) | 1); }
    let time = (sec / 3600) << 11 | (sec % 3600 / 60) << 5 | (sec % 60) / 2;
    ((time as u16), (((y - 1980).min(127)) << 9 | m << 5 | d) as u16)
}

/// CRC32 slicing-by-8: 바이트 단위보다 몇 배 빨라서 10GbE에서도 병목이 안 됨
fn tables() -> &'static [[u32; 256]; 8] {
    static T: OnceLock<[[u32; 256]; 8]> = OnceLock::new();
    T.get_or_init(|| {
        let mut t = [[0u32; 256]; 8];
        for i in 0..256 {
            let mut c = i as u32;
            for _ in 0..8 { c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 }; }
            t[0][i] = c;
        }
        for i in 0..256 {
            for k in 1..8 { t[k][i] = (t[k - 1][i] >> 8) ^ t[0][(t[k - 1][i] & 0xFF) as usize]; }
        }
        t
    })
}

fn crc_update(t: &[[u32; 256]; 8], mut c: u32, b: &[u8]) -> u32 {
    let mut ch = b.chunks_exact(8);
    for x in &mut ch {
        let a = c ^ u32::from_le_bytes([x[0], x[1], x[2], x[3]]);
        c = t[7][(a & 0xFF) as usize] ^ t[6][((a >> 8) & 0xFF) as usize] ^ t[5][((a >> 16) & 0xFF) as usize] ^ t[4][(a >> 24) as usize]
            ^ t[3][x[4] as usize] ^ t[2][x[5] as usize] ^ t[1][x[6] as usize] ^ t[0][x[7] as usize];
    }
    for &x in ch.remainder() { c = t[0][((c ^ x as u32) & 0xFF) as usize] ^ (c >> 8); }
    c
}

#[cfg(test)]
mod t {
    use super::*;
    #[test]
    fn crc() {
        assert_eq!(!crc_update(tables(), !0, b"123456789"), 0xCBF4_3926);
        let long: Vec<u8> = (0..1000u32).map(|i| (i * 7) as u8).collect();
        let split = crc_update(tables(), crc_update(tables(), !0, &long[..333]), &long[333..]);
        assert_eq!(split, crc_update(tables(), !0, &long));
    }
    #[test]
    fn dos() {
        assert_eq!(dos_time(UNIX_EPOCH + std::time::Duration::from_secs(946_684_800)), (0, (20 << 9) | (1 << 5) | 1));
        assert_eq!(dos_time(UNIX_EPOCH + std::time::Duration::from_secs(1_709_210_096)), ((12 << 11 | 34 << 5 | 28) as u16, (44 << 9 | 2 << 5 | 29) as u16)); // 2024-02-29 12:34:56
    }
}
