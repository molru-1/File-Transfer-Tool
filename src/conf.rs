// 설정 저장: 줄마다 key=value, WOL 기기는 wol=이름<TAB>MAC.
// 보안 키가 들어 있어 유닉스에선 본인만 읽을 수 있게(0600) 저장. Windows는 사용자별 %APPDATA%.
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

#[derive(Default)]
pub struct Conf { kv: BTreeMap<String, String>, pub wol: Vec<(String, String)> }

fn path() -> Option<PathBuf> {
    let base = if cfg!(windows) {
        PathBuf::from(std::env::var_os("APPDATA")?)
    } else if cfg!(target_os = "macos") {
        PathBuf::from(std::env::var_os("HOME")?).join("Library/Application Support")
    } else {
        std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".config")))?
    };
    Some(base.join("lanshare").join("config.txt"))
}

impl Conf {
    pub fn load() -> Self {
        let mut c = Conf::default();
        let Some(text) = path().and_then(|p| fs::read_to_string(p).ok()) else { return c };
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            if k == "wol" {
                if let Some((n, m)) = v.split_once('\t') { c.wol.push((n.into(), m.into())); }
            } else {
                c.kv.insert(k.into(), v.into());
            }
        }
        c
    }

    pub fn get(&self, k: &str) -> String { self.kv.get(k).cloned().unwrap_or_default() }

    pub fn set(&mut self, k: &str, v: &str) { self.kv.insert(k.into(), v.replace(['\n', '\r'], "")); }

    pub fn save(&self) {
        let Some(p) = path() else { return };
        let _ = fs::create_dir_all(p.parent().unwrap());
        let mut s: String = self.kv.iter().map(|(k, v)| format!("{k}={v}\n")).collect();
        for (n, m) in &self.wol { s += &format!("wol={}\t{}\n", n.replace(['\t', '\n'], " "), m); }
        let mut o = fs::OpenOptions::new();
        o.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
        if let Ok(mut f) = o.open(&p) { let _ = std::io::Write::write_all(&mut f, s.as_bytes()); }
    }
}
