//! Host (controlled machine) session loop.
//!
//! Ways in:
//!   * [`run_host`] — via the relay (rendezvous by device id; works through NAT).
//!   * [`run_host_direct`] — listen on a TCP port (same LAN / reachable host).
//!   * [`serve_host_opts`] — over any ready stream (direct TCP, P2P/QUIC), with
//!     the full option set (approval, trusted devices, 2FA, events…).
//!
//! Access decision, after the Noise handshake (so the peer's key fingerprint
//! and name are known):
//!   1. trusted (paired) device          → accepted (2FA still asked if on)
//!   2. open access ("unattended")       → accepted (2FA still asked if on)
//!   3. correct password                 → accepted (2FA still asked if on)
//!   4. no password typed + approver     → ask the user Allow/Deny (no 2FA)
//!   5. otherwise                        → rejected (failures are rate-limited)

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use elo_protocol::{decode_msg, encode_msg, MonitorInfo, Permissions, SessionMsg};
use elo_session::{handshake_responder, EncryptedStream, Keypair};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

use crate::audio::AudioCapture;
use crate::clipboard::{ClipOut, ClipProgress, ClipboardBridge};
use crate::codec::Encoder;
use crate::codec_h264::H264Encoder;
use crate::rendezvous::{auth_proof, register_host};
use crate::support::{HostSupport, SupportDone, SupportPolicy};
use crate::transfer::{chunks, reset_clip_dir, stage_clip_files, IncomingSet};
use crate::{totp, Capture, InputSink};

/// Who is connecting.
#[derive(Debug, Clone)]
pub struct PeerInfo {
    /// Display name the controller sent (`Hello`).
    pub name: String,
    /// Hex of the controller's static Noise key — stable per device.
    pub fingerprint: String,
}

/// Something that happened on the host side, for UI / logs / overlays.
#[derive(Clone)]
pub enum HostEvent {
    Connected { peer: PeerInfo, session: HostSessionHandle },
    Disconnected { peer: PeerInfo },
    AuthFailed { peer: PeerInfo, reason: String },
    /// Operator pointer (view-only sessions). `x`,`y` are relative to `area`
    /// (the captured monitor in virtual-desktop pixels: x, y, width, height).
    Pointer { x: i32, y: i32, area: (i32, i32, u32, u32) },
    Chat { peer: PeerInfo, text: String },
    FileReceived { path: PathBuf },
    /// Começou a enviar arquivos copiados no host (Ctrl+C) ao controlador.
    ClipboardFilesSending { count: usize, bytes: u64 },
    /// Terminou de enviar `count` arquivos copiados.
    ClipboardFilesSent { count: usize },
    /// `count` arquivos do controlador foram colocados na área de transferência do host.
    ClipboardFilesReceived { count: usize },
    /// Aviso para a UI (pasta ignorada, limite excedido, falha de envio…).
    Notice(String),
    /// O acesso de suporte (SSH) do controlador foi ativado/desativado.
    SupportActive { peer: PeerInfo, active: bool },
}

/// Control a live host session from the host's own UI.
#[derive(Clone)]
pub struct HostSessionHandle {
    out: mpsc::Sender<Vec<u8>>,
    cancel: watch::Sender<bool>,
}

impl HostSessionHandle {
    /// Send a chat line to the operator.
    pub async fn send_chat(&self, text: &str) {
        let _ = self.out.send(encode_msg(&SessionMsg::Chat(text.to_string()))).await;
    }
    /// End the session now (kick the operator).
    pub fn disconnect(&self) {
        let _ = self.cancel.send(true);
    }
}

/// Envia conteúdo do host para o controlador conectado na sessão ativa.
///
/// É entregue à UI do host por [`HostOptions::link_out`] quando uma sessão fica
/// ativa e removido (`None`) ao desconectar. Os métodos são "dispare e esqueça":
/// agendam o envio na runtime Tokio da sessão, usando o mesmo canal de saída do
/// loop do host (logo, respeitam o backpressure do caminho de transferência em
/// chunks — `FileOffer`/`FileChunk`/`FileDone`, CHUNK de 60 KiB).
#[derive(Clone)]
pub struct HostLink {
    out: mpsc::Sender<Vec<u8>>,
    rt: tokio::runtime::Handle,
}

impl HostLink {
    /// Envia um arquivo ao controlador conectado (chunked, em segundo plano).
    pub fn send_file(&self, name: String, data: Vec<u8>) {
        let out = self.out.clone();
        self.rt.spawn(async move {
            let id: elo_protocol::TransferId = rand::random();
            if out.send(encode_msg(&SessionMsg::FileOffer { id, name, size: data.len() as u64 })).await.is_err() {
                return;
            }
            for (offset, chunk) in chunks(&data) {
                if out.send(encode_msg(&SessionMsg::FileChunk { id, offset, data: chunk.to_vec() })).await.is_err() {
                    return;
                }
            }
            let _ = out.send(encode_msg(&SessionMsg::FileDone { id })).await;
        });
    }

    /// Envia texto para a área de transferência do controlador (em segundo plano).
    pub fn send_clipboard(&self, text: String) {
        let out = self.out.clone();
        self.rt.spawn(async move {
            let _ = out.send(encode_msg(&SessionMsg::Clipboard(text))).await;
        });
    }
}

tokio::task_local! {
    /// Motivo de recusa definido pelo approver (ver [`set_deny_reason`]).
    static DENY_REASON: std::cell::RefCell<Option<String>>;
}

/// Chamado de dentro do future de um [`ApproveFn`] que vai devolver `false`:
/// o texto é enviado ao controlador (como `Chat` logo antes de `AuthFailed`) e
/// aparece no erro de conexão dele. Fora de um approver, não faz nada.
pub fn set_deny_reason(reason: impl Into<String>) {
    let reason = reason.into();
    let _ = DENY_REASON.try_with(|r| *r.borrow_mut() = Some(reason));
}

/// Async "Allow?" callback: returns true to allow.
pub type ApproveFn = Arc<dyn Fn(PeerInfo) -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync>;
/// Event sink.
pub type EventFn = Arc<dyn Fn(HostEvent) + Send + Sync>;

#[derive(Clone)]
pub struct HostOptions {
    /// Password accepted without approval. Empty = no password path.
    pub password: String,
    /// "Unattended access": anyone who reaches this host is accepted.
    pub open_access: bool,
    /// Fingerprints (hex) of paired devices accepted without password/approval.
    pub trusted: Vec<String>,
    /// When set, password/open/trusted logins must also give a TOTP code.
    pub totp_secret: Option<Vec<u8>>,
    /// Asks the local user when a controller connects without a password.
    pub approver: Option<ApproveFn>,
    pub on_event: Option<EventFn>,
    pub permissions: Permissions,
    pub fps: u32,
    pub download_dir: PathBuf,
    /// Use H.264 when the controller supports it.
    pub prefer_h264: bool,
    /// Report the operator's pointer (view-only sessions) via `on_event`.
    pub show_pointer: bool,
    /// Receptáculo para o [`HostLink`] da sessão ativa. Quando uma sessão de
    /// controlador fica ativa, o host grava `Some(link)`; ao desconectar, `None`.
    /// A UI do host lê daqui para enviar arquivos/clipboard ao controlador.
    pub link_out: Option<std::sync::Arc<std::sync::Mutex<Option<HostLink>>>>,
    /// Pasta onde os arquivos colados pela área de transferência ficam até o
    /// Ctrl+V. O conteúdo antigo é apagado a cada sessão.
    pub clip_dir: PathBuf,
    /// O que fazer com pedidos de acesso de suporte por SSH.
    pub support_policy: SupportPolicy,
    /// Pergunta ao usuário do host (usado com [`SupportPolicy::Ask`]; sem isto, nega).
    pub support_approver: Option<ApproveFn>,
    /// Destino dos túneis de suporte. Padrão `127.0.0.1:22`; existe só para testes.
    pub support_target: String,
    /// Só para testes: pula a preparação do sshd (e a exigência do Windows).
    pub support_skip_provision: bool,
}

impl HostOptions {
    /// Password-only options (the classic behaviour).
    pub fn with_password(password: &str, permissions: Permissions, fps: u32, download_dir: PathBuf) -> Self {
        let clip_dir = download_dir.join(".elo-colar");
        Self {
            password: password.to_string(),
            open_access: false,
            trusted: Vec::new(),
            totp_secret: None,
            approver: None,
            on_event: None,
            permissions,
            fps,
            download_dir,
            prefer_h264: true,
            show_pointer: true,
            link_out: None,
            clip_dir,
            support_policy: SupportPolicy::Ask,
            support_approver: None,
            support_target: "127.0.0.1:22".to_string(),
            support_skip_provision: false,
        }
    }

    fn emit(&self, ev: HostEvent) {
        if let Some(f) = &self.on_event {
            f(ev);
        }
    }
}

/// Host reachable through the relay by its device id.
pub struct HostConfig {
    pub relay: String,
    pub device_id: String,
    pub keypair: Keypair,
    pub password: String,
    pub permissions: Permissions,
    pub fps: u32,
    pub download_dir: PathBuf,
}

/// Host that listens directly for a controller (no relay).
pub struct DirectHostConfig {
    /// Address to bind, e.g. `0.0.0.0:9000`.
    pub bind: String,
    pub keypair: Keypair,
    pub password: String,
    pub permissions: Permissions,
    pub fps: u32,
    pub download_dir: PathBuf,
}

/// Serve one controller via the relay (key pinned to the relay's advert).
pub async fn run_host<C, I>(cfg: HostConfig, capture: C, input: I) -> Result<()>
where
    C: Capture + 'static,
    I: InputSink + 'static,
{
    let (stream, peer_pubkey) = register_host(&cfg.relay, &cfg.device_id, &cfg.keypair.public).await?;
    let enc = handshake_responder(stream, &cfg.keypair).await?;
    if enc.remote_static() != peer_pubkey.as_slice() {
        bail!("peer static key does not match the key the relay advertised — possible MITM");
    }
    let opts = HostOptions::with_password(&cfg.password, cfg.permissions, cfg.fps, cfg.download_dir);
    serve_host_enc(enc, opts, move || Ok((capture, input))).await
}

/// Accept one direct controller connection on `cfg.bind`, then return.
pub async fn run_host_direct<C, I>(cfg: DirectHostConfig, capture: C, input: I) -> Result<()>
where
    C: Capture + 'static,
    I: InputSink + 'static,
{
    let listener = TcpListener::bind(&cfg.bind).await?;
    info!(bind = %cfg.bind, "direct host listening");
    let (stream, peer) = listener.accept().await?;
    info!(%peer, "direct controller connected");
    let opts = HostOptions::with_password(&cfg.password, cfg.permissions, cfg.fps, cfg.download_dir);
    serve_host_opts(stream, &cfg.keypair, opts, move || Ok((capture, input))).await
}

/// Classic entry point: password only, backend already created.
#[allow(clippy::too_many_arguments)]
pub async fn serve_host_on<S, C, I>(
    stream: S,
    keypair: &Keypair,
    password: &str,
    permissions: Permissions,
    fps: u32,
    download_dir: PathBuf,
    capture: C,
    input: I,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    C: Capture + 'static,
    I: InputSink + 'static,
{
    let opts = HostOptions::with_password(password, permissions, fps, download_dir);
    serve_host_opts(stream, keypair, opts, move || Ok((capture, input))).await
}

/// Full entry point. The capture/input backend is created by `make_backend`
/// only after the peer is accepted (no screen capture for probes or rejected
/// peers).
pub async fn serve_host_opts<S, C, I, F>(stream: S, keypair: &Keypair, opts: HostOptions, make_backend: F) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    C: Capture + 'static,
    I: InputSink + 'static,
    F: FnOnce() -> Result<(C, I)> + Send,
{
    let enc = tokio::time::timeout(Duration::from_secs(20), handshake_responder(stream, keypair))
        .await
        .map_err(|_| anyhow::anyhow!("handshake timed out"))??;
    serve_host_enc(enc, opts, make_backend).await
}

// ---------------------------------------------------------------------------
// Brute-force protection: after 5 failures within 60 s, refuse for 60 s.
// ---------------------------------------------------------------------------

static FAILURES: StdMutex<Vec<Instant>> = StdMutex::new(Vec::new());

/// Sem nenhuma mensagem do controlador por este tempo, a sessão é encerrada
/// (o controlador manda `Ping` a cada 15 s, mesmo só visualizando).
const IDLE_TIMEOUT: Duration = Duration::from_secs(90);

/// Instante da última mensagem recebida de um controlador (diagnóstico).
static LAST_ACTIVITY: StdMutex<Option<Instant>> = StdMutex::new(None);

/// Quando chegou a última mensagem de um controlador numa sessão (se houve).
pub fn last_controller_activity() -> Option<Instant> {
    *LAST_ACTIVITY.lock().unwrap()
}

fn locked_out() -> bool {
    let mut f = FAILURES.lock().unwrap();
    f.retain(|t| t.elapsed() < Duration::from_secs(60));
    f.len() >= 5
}

fn record_failure() {
    FAILURES.lock().unwrap().push(Instant::now());
}

#[derive(PartialEq)]
enum Path {
    Trusted,
    Open,
    Password,
    Approved,
}

async fn recv_msg<S>(enc: &mut EncryptedStream<S>, secs: u64) -> Result<SessionMsg>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    let bytes = tokio::time::timeout(Duration::from_secs(secs), enc.recv())
        .await
        .map_err(|_| anyhow::anyhow!("peer timed out"))??;
    Ok(decode_msg(&bytes)?)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

enum CaptureCmd {
    Select(u32),
}

async fn serve_host_enc<S, C, I, F>(mut enc: EncryptedStream<S>, opts: HostOptions, make_backend: F) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    C: Capture + 'static,
    I: InputSink + 'static,
    F: FnOnce() -> Result<(C, I)> + Send,
{
    let fingerprint = hex(enc.remote_static());

    // ---- who is it ----
    let name = match recv_msg(&mut enc, 15).await? {
        SessionMsg::Hello { name } => name.chars().take(64).collect::<String>(),
        _ => "desconhecido".to_string(),
    };
    let peer = PeerInfo { name, fingerprint };

    // ---- authenticate ----
    let fail = |reason: &str| {
        record_failure();
        opts.emit(HostEvent::AuthFailed { peer: peer.clone(), reason: reason.to_string() });
        warn!(peer = %peer.name, fp = %&peer.fingerprint[..16.min(peer.fingerprint.len())], %reason, "access refused");
    };
    if locked_out() {
        let _ = enc.send(&encode_msg(&SessionMsg::AuthFailed)).await;
        opts.emit(HostEvent::AuthFailed { peer: peer.clone(), reason: "too many failed attempts".into() });
        bail!("locked out after repeated failures");
    }
    let salt: [u8; 16] = rand::random();
    enc.send(&encode_msg(&SessionMsg::AuthRequired { salt })).await?;
    let proof = match recv_msg(&mut enc, 30).await? {
        SessionMsg::AuthSubmit { proof } => proof,
        _ => Vec::new(),
    };
    let typed_empty = proof == auth_proof(&salt, "");
    let pw_ok = !opts.password.is_empty() && proof == auth_proof(&salt, &opts.password);

    let mut deny_reason: Option<String> = None;
    let path = if opts.trusted.iter().any(|t| t.eq_ignore_ascii_case(&peer.fingerprint)) {
        Some(Path::Trusted)
    } else if opts.open_access {
        Some(Path::Open)
    } else if pw_ok {
        Some(Path::Password)
    } else if typed_empty {
        match &opts.approver {
            Some(ask) => {
                let fut = ask(peer.clone());
                let (allowed, reason) = DENY_REASON
                    .scope(std::cell::RefCell::new(None), async move {
                        let allowed = tokio::time::timeout(Duration::from_secs(120), fut).await.unwrap_or(false);
                        (allowed, DENY_REASON.with(|r| r.borrow_mut().take()))
                    })
                    .await;
                if !allowed {
                    deny_reason = reason;
                }
                allowed.then_some(Path::Approved)
            }
            None => None,
        }
    } else {
        None
    };
    let Some(path) = path else {
        tokio::time::sleep(Duration::from_secs(1)).await;
        if let Some(reason) = &deny_reason {
            // Controladores novos guardam o texto e o mostram no erro; os antigos
            // abortam com "expected auth result, got Chat(...)", que também o exibe.
            let _ = enc.send(&encode_msg(&SessionMsg::Chat(reason.clone()))).await;
        }
        let _ = enc.send(&encode_msg(&SessionMsg::AuthFailed)).await;
        fail(match &deny_reason {
            Some(r) => r.as_str(),
            None if typed_empty => "denied or no approver",
            None => "wrong password",
        });
        bail!("controller failed authentication");
    };

    // ---- second factor ----
    if path != Path::Approved {
        if let Some(secret) = &opts.totp_secret {
            enc.send(&encode_msg(&SessionMsg::TwoFaRequired)).await?;
            let code = match recv_msg(&mut enc, 120).await? {
                SessionMsg::TwoFaSubmit { code } => code,
                _ => String::new(),
            };
            if !totp::verify(secret, &code, totp::now()) {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let _ = enc.send(&encode_msg(&SessionMsg::AuthFailed)).await;
                fail("wrong 2FA code");
                bail!("wrong 2FA code");
            }
        }
    }
    enc.send(&encode_msg(&SessionMsg::AuthOk)).await?;

    // ---- capabilities ----
    let (want_h264, want_audio) = match recv_msg(&mut enc, 10).await {
        Ok(SessionMsg::Caps { h264, audio }) => (h264, audio),
        _ => (false, false),
    };

    // ---- backend (only now that the peer is accepted) ----
    let (mut capture, mut input) = make_backend()?;
    let permissions = opts.permissions;
    enc.send(&encode_msg(&SessionMsg::Permissions(permissions))).await?;
    let (width, height) = (capture.width(), capture.height());
    enc.send(&encode_msg(&SessionMsg::ScreenInfo { width, height })).await?;
    let monitors = capture.monitors();
    if !monitors.is_empty() {
        enc.send(&encode_msg(&SessionMsg::Monitors { list: monitors.clone() })).await?;
    }
    let area0 = current_area(&monitors, width, height);
    input.set_area(area0.0, area0.1, area0.2, area0.3);
    info!(peer = %peer.name, width, height, "host session established");

    let (tx, mut rx) = enc.split();
    let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(64);
    let (cancel_tx, mut cancel_rx) = watch::channel(false);
    opts.emit(HostEvent::Connected {
        peer: peer.clone(),
        session: HostSessionHandle { out: out_tx.clone(), cancel: cancel_tx },
    });

    // Publica o canal de saída desta sessão para a UI do host (envio de
    // arquivos/clipboard ao controlador). Limpo ao desconectar.
    if let Some(slot) = &opts.link_out {
        *slot.lock().unwrap() = Some(HostLink { out: out_tx.clone(), rt: tokio::runtime::Handle::current() });
    }

    // Writer: the single owner of the encrypted sender.
    let mut sender = tx;
    let mut writer = tokio::spawn(async move {
        while let Some(bytes) = out_rx.recv().await {
            if sender.send(&bytes).await.is_err() {
                break;
            }
        }
    });

    // Capture + encode, with monitor switching.
    let (area_tx, mut area_rx) = watch::channel(area0);
    let (cmd_tx, mut cmd_rx) = mpsc::channel::<CaptureCmd>(4);
    let frame_tx = out_tx.clone();
    let fps = opts.fps.max(1);
    let use_h264 = want_h264 && opts.prefer_h264 && crate::codec_h264::available();
    let capturer = tokio::spawn(async move {
        let mut vw = VideoEncoder::new(width, height, fps, use_h264);
        let (mut cur_w, mut cur_h) = (width, height);
        let mut ticker = tokio::time::interval(Duration::from_millis(1000 / fps as u64));
        let mut n: u64 = 0;
        loop {
            tokio::select! {
                _ = ticker.tick() => {}
                cmd = cmd_rx.recv() => {
                    match cmd {
                        Some(CaptureCmd::Select(i)) => {
                            if let Err(e) = capture.select_monitor(i).await {
                                warn!(error = %e, "monitor switch failed");
                                continue;
                            }
                            let (w, h) = (capture.width(), capture.height());
                            cur_w = w;
                            cur_h = h;
                            vw = VideoEncoder::new(w, h, fps, use_h264);
                            let mons = capture.monitors();
                            let _ = area_tx.send(current_area(&mons, w, h));
                            let _ = frame_tx.send(encode_msg(&SessionMsg::ScreenInfo { width: w, height: h })).await;
                            if !mons.is_empty() {
                                let _ = frame_tx.send(encode_msg(&SessionMsg::Monitors { list: mons })).await;
                            }
                        }
                        None => break,
                    }
                    continue;
                }
            }
            let buf = match capture.frame().await {
                Ok(b) => b,
                Err(e) => {
                    warn!(error = %e, "frame capture failed");
                    continue;
                }
            };
            // Resolution can change mid-session (display settings, rotation):
            // follow it with a new encoder and tell the controller.
            let (cw, ch) = (capture.width(), capture.height());
            if (cw, ch) != (cur_w, cur_h) && buf.len() == (cw as usize * ch as usize * 4) {
                cur_w = cw;
                cur_h = ch;
                vw = VideoEncoder::new(cw, ch, fps, use_h264);
                let mons = capture.monitors();
                let _ = area_tx.send(current_area(&mons, cw, ch));
                let _ = frame_tx.send(encode_msg(&SessionMsg::ScreenInfo { width: cw, height: ch })).await;
            }
            if buf.len() != cur_w as usize * cur_h as usize * 4 {
                continue;
            }
            n += 1;
            let force_key = n % (fps as u64 * 3) == 0;
            let msg = match vw.encode(&buf, force_key) {
                Ok(Some(m)) => m,
                Ok(None) => continue,
                Err(e) => {
                    warn!(error = %e, "encode failed");
                    continue;
                }
            };
            if frame_tx.send(encode_msg(&msg)).await.is_err() {
                break;
            }
        }
    });

    // Audio (loopback) → controller.
    let mut _audio: Option<AudioCapture> = None;
    let mut audio_task = None;
    if want_audio && permissions.audio && crate::audio::available() {
        let (atx, mut arx) = mpsc::channel::<(u32, u16, Vec<u8>)>(64);
        match AudioCapture::start(atx) {
            Ok(a) => {
                _audio = Some(a);
                let otx = out_tx.clone();
                audio_task = Some(tokio::spawn(async move {
                    while let Some((rate, channels, pcm)) = arx.recv().await {
                        if otx.send(encode_msg(&SessionMsg::Audio { rate, channels, pcm })).await.is_err() {
                            break;
                        }
                    }
                }));
            }
            Err(e) => warn!(error = %e, "audio capture unavailable"),
        }
    }

    // Clipboard (text and files) both ways.
    let files_ok = permissions.file_transfer && permissions.clipboard;
    if files_ok {
        reset_clip_dir(&opts.clip_dir).await;
    }
    let (clip_tx, mut clip_rx) = mpsc::channel::<ClipOut>(8);
    let clipboard = if permissions.clipboard { ClipboardBridge::start(clip_tx, files_ok) } else { None };
    let clip_out = out_tx.clone();
    let clip_events = opts.on_event.clone();
    let clip_task = tokio::spawn(async move {
        let emit = move |e: HostEvent| {
            if let Some(f) = &clip_events {
                f(e);
            }
        };
        while let Some(c) = clip_rx.recv().await {
            match c {
                ClipOut::Text(t) => {
                    if clip_out.send(encode_msg(&SessionMsg::Clipboard(t))).await.is_err() {
                        break;
                    }
                }
                ClipOut::Files(paths) if files_ok => {
                    crate::clipboard::send_files(&clip_out, paths, &mut |p| match p {
                        ClipProgress::Sending { count, bytes } => emit(HostEvent::ClipboardFilesSending { count, bytes }),
                        ClipProgress::Sent { count } => emit(HostEvent::ClipboardFilesSent { count }),
                        ClipProgress::Notice(n) => emit(HostEvent::Notice(n)),
                    })
                    .await;
                }
                ClipOut::Files(_) => {}
                ClipOut::Notice(n) => emit(HostEvent::Notice(n)),
            }
        }
    });

    // Acesso de suporte (SSH por túnel).
    let mut support = HostSupport::new();
    let (sup_tx, mut sup_rx) = mpsc::channel::<SupportDone>(2);

    // Receive loop.
    let mut incoming = IncomingSet::new();
    let mut area = area0;
    let mut blocked = false;
    // The cancel sender lives in the HostSessionHandle; if nobody kept it, the
    // channel just closes — that must not end the session.
    let mut cancel_alive = true;
    let mut last_rx = tokio::time::Instant::now();
    *LAST_ACTIVITY.lock().unwrap() = Some(Instant::now());
    let result: Result<()> = loop {
        let bytes = tokio::select! {
            r = rx.recv() => match r {
                Ok(b) => {
                    last_rx = tokio::time::Instant::now();
                    *LAST_ACTIVITY.lock().unwrap() = Some(Instant::now());
                    b
                }
                Err(_) => break Ok(()),
            },
            // Conexão meio-aberta (o controlador sumiu sem fechar): sem isto a
            // sessão ficaria "ativa" para sempre.
            _ = tokio::time::sleep_until(last_rx + IDLE_TIMEOUT) => {
                warn!(peer = %peer.name, "controller silent for 90 s; ending session");
                break Ok(());
            }
            // O envio falhou (conexão caiu): não há mais sessão.
            _ = &mut writer => {
                info!(peer = %peer.name, "send side closed; ending session");
                break Ok(());
            }
            Some(done) = sup_rx.recv() => {
                support.on_done(done.ok);
                if done.ok {
                    opts.emit(HostEvent::SupportActive { peer: peer.clone(), active: true });
                }
                let _ = out_tx
                    .send(encode_msg(&SessionMsg::SupportReply { ok: done.ok, user: done.user, error: done.error }))
                    .await;
                continue;
            }
            r = cancel_rx.changed(), if cancel_alive => {
                match r {
                    Ok(()) if *cancel_rx.borrow() => {
                        info!("session ended by the host");
                        break Ok(());
                    }
                    Ok(()) => continue,
                    Err(_) => {
                        cancel_alive = false;
                        continue;
                    }
                }
            }
        };
        if area_rx.has_changed().unwrap_or(false) {
            area = *area_rx.borrow_and_update();
            input.set_area(area.0, area.1, area.2, area.3);
        }
        let msg = match decode_msg(&bytes) {
            Ok(m) => m,
            Err(e) => {
                warn!(error = %e, "undecodable session message");
                continue;
            }
        };
        match msg {
            SessionMsg::Input(ev) => {
                if permissions.control {
                    if let Err(e) = input.inject(ev) {
                        warn!(error = %e, "input injection failed");
                    }
                }
            }
            SessionMsg::Pointer { x, y } => {
                if !permissions.control && opts.show_pointer {
                    opts.emit(HostEvent::Pointer { x, y, area });
                }
            }
            SessionMsg::SelectMonitor { index } => {
                let _ = cmd_tx.send(CaptureCmd::Select(index)).await;
            }
            SessionMsg::SendSas => {
                if permissions.control {
                    if let Err(e) = input.send_sas() {
                        warn!(error = %e, "Ctrl+Alt+Del failed");
                        let _ = out_tx.send(encode_msg(&SessionMsg::Chat(format!("[Ctrl+Alt+Del indisponível: {e}]")))).await;
                    }
                }
            }
            SessionMsg::BlockInput { on } => {
                let (state, error) = if !permissions.control {
                    (blocked, Some("sem permissão de controle".to_string()))
                } else {
                    match input.set_block_local(on) {
                        Ok(()) => {
                            blocked = on;
                            info!(peer = %peer.name, on, "entrada local {}", if on { "bloqueada" } else { "desbloqueada" });
                            (on, None)
                        }
                        Err(e) => {
                            warn!(error = %e, on, "set_block_local falhou");
                            (blocked, Some(e.to_string()))
                        }
                    }
                };
                let _ = out_tx.send(encode_msg(&SessionMsg::InputBlocked { on: state, error })).await;
            }
            SessionMsg::Clipboard(text) => {
                if let Some(c) = &clipboard {
                    c.set(text);
                }
            }
            SessionMsg::Chat(text) => {
                info!(from = %peer.name, chat = %text);
                opts.emit(HostEvent::Chat { peer: peer.clone(), text });
            }
            SessionMsg::Ping => {
                let _ = out_tx.send(encode_msg(&SessionMsg::Pong)).await;
            }
            SessionMsg::FileOffer { id, name, size } => {
                let refused = if !permissions.file_transfer {
                    Some("file transfer not permitted".to_string())
                } else {
                    incoming.offer(id, &name, size).err().map(|e| e.to_string())
                };
                if let Some(reason) = refused {
                    let _ = out_tx.send(encode_msg(&SessionMsg::FileCancel { id, reason })).await;
                }
            }
            SessionMsg::FileChunk { id, offset, data } => {
                if let Err(e) = incoming.chunk(id, offset, &data) {
                    warn!(error = %e, "bad file chunk");
                }
            }
            SessionMsg::FileCancel { id, .. } => incoming.cancel(id),
            SessionMsg::FileDone { id } => match incoming.finish(id, &opts.download_dir).await {
                Some(Ok(path)) => {
                    info!(?path, "received file");
                    opts.emit(HostEvent::FileReceived { path });
                }
                Some(Err(e)) => warn!(error = %e, "receiving file failed"),
                None => {}
            },
            SessionMsg::ClipboardFiles { ids } => {
                if files_ok {
                    let staged = stage_clip_files(&mut incoming, &ids, &opts.clip_dir).await;
                    if !staged.is_empty() {
                        let count = staged.len();
                        if let Some(c) = &clipboard {
                            c.set_files(staged);
                        }
                        opts.emit(HostEvent::ClipboardFilesReceived { count });
                    }
                }
            }
            SessionMsg::SupportRequest { pubkey } => {
                if support.busy() {
                    let reply = SessionMsg::SupportReply { ok: false, user: String::new(), error: Some("já existe um acesso de suporte nesta sessão".into()) };
                    let _ = out_tx.send(encode_msg(&reply)).await;
                } else {
                    support.request(
                        peer.clone(),
                        pubkey,
                        opts.support_policy,
                        opts.support_approver.clone(),
                        opts.support_skip_provision,
                        sup_tx.clone(),
                    );
                }
            }
            SessionMsg::SupportStop => {
                if support.stop().await {
                    opts.emit(HostEvent::SupportActive { peer: peer.clone(), active: false });
                }
            }
            SessionMsg::TunnelOpen { id } => support.tunnel_open(id, &opts.support_target, &out_tx).await,
            SessionMsg::TunnelData { id, data } => support.tunnel_data(id, data, &out_tx).await,
            SessionMsg::TunnelClose { id } => support.tunnel_close(id),
            _ => {}
        }
    };

    // Never leave the host's keyboard/mouse locked after the session ends
    // (normal end, error, cancel, or replaced by another session).
    if blocked {
        if let Err(e) = input.set_block_local(false) {
            warn!(error = %e, "falha ao desbloquear a entrada local");
        } else {
            info!(peer = %peer.name, "entrada local desbloqueada (fim da sessão)");
        }
    }
    // O acesso de suporte nunca sobrevive à sessão: fecha túneis, remove a chave e
    // devolve o sshd ao estado anterior (também no cancelamento, via Drop).
    if support.stop().await {
        opts.emit(HostEvent::SupportActive { peer: peer.clone(), active: false });
    }
    drop(input);
    capturer.abort();
    writer.abort();
    clip_task.abort();
    if let Some(t) = audio_task {
        t.abort();
    }
    drop(clipboard);
    if let Some(slot) = &opts.link_out {
        // Só limpa se ainda for o desta sessão (uma sessão nova pode já ter
        // assumido o lugar).
        let mut g = slot.lock().unwrap();
        if g.as_ref().is_some_and(|l| l.out.same_channel(&out_tx)) {
            *g = None;
        }
    }
    opts.emit(HostEvent::Disconnected { peer });
    result
}

/// The captured monitor's virtual-desktop rect (falls back to 0,0,w,h).
fn current_area(monitors: &[MonitorInfo], w: u32, h: u32) -> (i32, i32, u32, u32) {
    monitors
        .iter()
        .find(|m| m.current)
        .map(|m| (m.x, m.y, m.width, m.height))
        .unwrap_or((0, 0, w, h))
}

/// Tile codec or H.264, behind one interface. Falls back to tiles if H.264 fails.
enum VideoEncoder {
    Tiles(Encoder),
    H264 { enc: H264Encoder, w: u32, h: u32, fallback: Option<Encoder> },
}

impl VideoEncoder {
    fn new(w: u32, h: u32, fps: u32, h264: bool) -> Self {
        if h264 {
            let kbps = ((w as u64 * h as u64 * fps as u64) / 20_000).clamp(800, 6000) as u32;
            match H264Encoder::new(w, h, fps, kbps) {
                Ok(enc) => return VideoEncoder::H264 { enc, w, h, fallback: None },
                Err(e) => warn!(error = %e, "H.264 unavailable, using tile codec"),
            }
        }
        VideoEncoder::Tiles(Encoder::new(w, h))
    }

    fn encode(&mut self, bgra: &[u8], force_key: bool) -> Result<Option<SessionMsg>> {
        match self {
            VideoEncoder::Tiles(e) => {
                if force_key {
                    e.force_keyframe();
                }
                Ok(Some(SessionMsg::Frame(e.encode(bgra)?)))
            }
            VideoEncoder::H264 { enc, w, h, fallback } => {
                if let Some(t) = fallback {
                    return Ok(Some(SessionMsg::Frame(t.encode(bgra)?)));
                }
                match enc.encode(bgra, force_key) {
                    Ok((data, key)) if !data.is_empty() => {
                        Ok(Some(SessionMsg::FrameH264 { width: *w, height: *h, key, data }))
                    }
                    Ok(_) => Ok(None),
                    Err(e) => {
                        warn!(error = %e, "H.264 encode failed; switching to tile codec");
                        let mut t = Encoder::new(*w, *h);
                        let f = t.encode(bgra)?;
                        *fallback = Some(t);
                        Ok(Some(SessionMsg::Frame(f)))
                    }
                }
            }
        }
    }
}
