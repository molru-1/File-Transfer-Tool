// 내장 SSH 클라이언트. 서버 키는 OpenSSH와 같은 ~/.ssh/known_hosts로 확인:
// 처음 보는 서버는 지문을 사용자에게 보여주고, 키가 바뀐 서버는 접속을 거부함 (중간자 공격 방지).
use crate::term::{self, Input, Term};
use eframe::egui;
use russh::keys::{self, HashAlg, PrivateKeyWithHashAlg};
use russh::{client, Channel, ChannelMsg, Disconnect};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

#[derive(Clone)]
pub struct Params {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    pub key_path: String,
    pub passphrase: String,
    /// 사용자가 확인하고 신뢰한 서버 지문
    pub trust: Option<String>,
}

pub enum Fail {
    /// 처음 보는 서버: 지문 확인 필요
    Unknown(String),
    /// known_hosts와 키가 다름: 위험
    Changed(String),
    Other(String),
}

struct H { host: String, port: u16, trust: Option<String>, verdict: Arc<Mutex<Option<Fail>>> }

impl client::Handler for H {
    type Error = russh::Error;

    async fn check_server_key(&mut self, k: &russh::keys::PublicKeyOrCertificate) -> Result<bool, Self::Error> {
        let key = match k {
            russh::keys::PublicKeyOrCertificate::PublicKey { key, .. } => key.clone(),
            russh::keys::PublicKeyOrCertificate::Certificate(c) => keys::PublicKey::new(c.public_key().clone(), ""),
        };
        let fp = key.fingerprint(HashAlg::Sha256).to_string();
        let mut v = self.verdict.lock().unwrap();
        match keys::check_known_hosts(&self.host, self.port, &key) {
            Ok(true) => Ok(true),
            Err(keys::Error::KeyChanged { .. }) => { *v = Some(Fail::Changed(fp)); Ok(false) }
            _ if self.trust.as_deref() == Some(fp.as_str()) => {
                let _ = keys::known_hosts::learn_known_hosts(&self.host, self.port, &key);
                Ok(true)
            }
            _ => { *v = Some(Fail::Unknown(fp)); Ok(false) }
        }
    }
}

fn es(e: impl std::fmt::Display) -> String { e.to_string() }

/// 접속·인증·셸 시작까지 마치고 터미널을 돌려줌 (백그라운드 스레드에서 호출)
pub fn connect(p: Params, ctx: egui::Context) -> Result<Term, Fail> {
    let (cols, rows) = (100u16, 30u16);
    let screen = term::new_screen(cols, rows);
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Input>();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), Fail>>();
    let sc = screen.clone();
    thread::spawn(move || {
        let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => { let _ = ready_tx.send(Err(Fail::Other(es(e)))); return; }
        };
        rt.block_on(async move {
            let verdict = Arc::new(Mutex::new(None));
            match session(&p, cols, rows, verdict.clone()).await {
                Err(e) => { let v = verdict.lock().unwrap().take(); let _ = ready_tx.send(Err(v.unwrap_or(Fail::Other(e)))); }
                Ok((h, ch)) => { let _ = ready_tx.send(Ok(())); pump(h, ch, rx, sc, ctx).await; }
            }
        });
    });
    ready_rx.recv().map_err(|_| Fail::Other("SSH 연결 스레드 오류".into()))??;
    Ok(Term::new(cols, rows, screen, Box::new(move |i| { let _ = tx.send(i); })))
}

async fn session(p: &Params, cols: u16, rows: u16, verdict: Arc<Mutex<Option<Fail>>>) -> Result<(client::Handle<H>, Channel<client::Msg>), String> {
    let cfg = Arc::new(client::Config { keepalive_interval: Some(Duration::from_secs(30)), ..Default::default() });
    let h = H { host: p.host.clone(), port: p.port, trust: p.trust.clone(), verdict };
    let mut s = tokio::time::timeout(Duration::from_secs(10), client::connect(cfg, (p.host.as_str(), p.port), h))
        .await
        .map_err(|_| "접속 시간이 초과되었습니다".to_string())?
        .map_err(|e| format!("접속 실패: {e}"))?;
    let auth = if p.key_path.trim().is_empty() {
        s.authenticate_password(&p.user, &p.password).await
    } else {
        let pass = (!p.passphrase.is_empty()).then_some(p.passphrase.as_str());
        let k = keys::load_secret_key(p.key_path.trim(), pass).map_err(|e| format!("키 파일을 읽을 수 없습니다: {e}"))?;
        let hash = s.best_supported_rsa_hash().await.map_err(es)?.flatten();
        s.authenticate_publickey(&p.user, PrivateKeyWithHashAlg::new(Arc::new(k), hash)).await
    };
    if !auth.map_err(es)?.success() { return Err("인증 실패: 사용자 이름과 비밀번호(또는 키)를 확인하세요".into()); }
    let ch = s.channel_open_session().await.map_err(es)?;
    ch.request_pty(false, "xterm-256color", cols as u32, rows as u32, 0, 0, &[]).await.map_err(es)?;
    ch.request_shell(false).await.map_err(es)?;
    Ok((s, ch))
}

async fn pump(h: client::Handle<H>, mut ch: Channel<client::Msg>, mut rx: tokio::sync::mpsc::UnboundedReceiver<Input>, sc: Arc<Mutex<term::Screen>>, ctx: egui::Context) {
    loop {
        tokio::select! {
            i = rx.recv() => match i {
                Some(Input::Data(d)) => if ch.data(&d[..]).await.is_err() { break },
                Some(Input::Resize(c, r)) => { let _ = ch.window_change(c as u32, r as u32, 0, 0).await; }
                None => break, // 창을 닫음
            },
            m = ch.wait() => match m {
                Some(ChannelMsg::Data { data }) | Some(ChannelMsg::ExtendedData { data, .. }) => {
                    sc.lock().unwrap().parser.process(&data);
                    ctx.request_repaint();
                }
                Some(ChannelMsg::Close) | None => break,
                _ => {}
            }
        }
    }
    sc.lock().unwrap().alive = false;
    ctx.request_repaint();
    let _ = h.disconnect(Disconnect::ByApplication, "", "").await;
}
