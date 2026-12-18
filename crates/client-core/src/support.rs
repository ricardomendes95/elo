//! Acesso de suporte por SSH, tunelado dentro da sessão cifrada.
//!
//! O controlador pede acesso com uma chave pública OpenSSH (`SupportRequest`); o
//! host (Windows) prepara o `sshd`, autoriza a chave e responde. Depois, cada
//! conexão TCP aceita localmente pelo controlador vira um túnel (`TunnelOpen` /
//! `TunnelData` / `TunnelClose`) até o `sshd` do host (127.0.0.1:22). Ao fim do
//! acesso — `SupportStop` ou fim da sessão, de qualquer jeito — o host remove a
//! chave e devolve o `sshd` ao estado anterior.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::{bail, Result};
use elo_protocol::{encode_msg, SessionMsg};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::controller::ControllerEvent;
use crate::host::{ApproveFn, PeerInfo};

/// Máximo de túneis simultâneos.
pub const MAX_TUNNELS: usize = 8;
/// Tamanho máximo de cada `TunnelData`.
const TUNNEL_CHUNK: usize = 32 * 1024;
/// Tamanho máximo da chave pública aceita.
const MAX_KEY_LEN: usize = 16 * 1024;
/// Quanto o host espera o usuário aprovar.
const APPROVE_TIMEOUT: Duration = Duration::from_secs(60);
/// Teto da preparação do `sshd` (somado à aprovação, cabe nos 180 s do controlador).
const PROVISION_TIMEOUT: Duration = Duration::from_secs(110);
/// Quanto o controlador espera a resposta do host.
const REPLY_TIMEOUT: Duration = Duration::from_secs(180);

/// O que o host faz ao receber um pedido de acesso de suporte.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SupportPolicy {
    /// Sempre nega.
    Disabled,
    /// Pergunta ao usuário (`support_approver`); sem approver, nega.
    #[default]
    Ask,
    /// Aceita sem perguntar.
    Allow,
}

/// Mensagem exibida quando o host não roda como serviço (sem privilégios).
const ERR_NEEDS_SERVICE: &str = "O acesso de suporte precisa do serviço do Elo instalado neste computador.";

// ---------------------------------------------------------------------------
// Chave pública
// ---------------------------------------------------------------------------

/// Valida uma chave pública OpenSSH de uma linha e devolve `tipo base64` (sem comentário).
pub fn validate_pubkey(s: &str) -> Result<String> {
    let t = s.trim();
    if t.is_empty() {
        bail!("chave pública vazia");
    }
    if t.len() >= MAX_KEY_LEN {
        bail!("chave pública grande demais");
    }
    if t.chars().any(|c| c.is_control()) {
        bail!("a chave pública deve ter uma única linha");
    }
    let mut parts = t.split_whitespace();
    let kind = parts.next().unwrap_or("");
    let data = parts.next().unwrap_or("");
    let known = kind == "ssh-ed25519" || kind == "ssh-rsa" || kind.starts_with("ecdsa-sha2-");
    if !known || !t.starts_with(kind) {
        bail!("tipo de chave não suportado (use ssh-ed25519, ssh-rsa ou ecdsa-sha2-*)");
    }
    if data.is_empty() || !data.chars().all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '/' || c == '=') {
        bail!("chave pública malformada");
    }
    Ok(format!("{kind} {data}"))
}

// ---------------------------------------------------------------------------
// Túneis (comum aos dois lados)
// ---------------------------------------------------------------------------

pub(crate) struct Tunnel {
    pub tx: mpsc::Sender<Vec<u8>>,
    pub task: Option<JoinHandle<()>>,
}

pub(crate) type TunnelMap = Arc<StdMutex<HashMap<u32, Tunnel>>>;

pub(crate) fn new_tunnel_map() -> TunnelMap {
    Arc::new(StdMutex::new(HashMap::new()))
}

/// Copia bytes entre o socket local e a sessão até um dos lados fechar.
pub(crate) fn spawn_pump(id: u32, stream: TcpStream, mut rx: mpsc::Receiver<Vec<u8>>, out: mpsc::Sender<Vec<u8>>, map: TunnelMap) -> JoinHandle<()> {
    tokio::spawn(async move {
        let (mut r, mut w) = stream.into_split();
        let mut buf = vec![0u8; TUNNEL_CHUNK];
        // true = o lado local fechou (avisamos o peer); false = o peer fechou/sessão caiu.
        let local_end = loop {
            tokio::select! {
                n = r.read(&mut buf) => match n {
                    Ok(0) | Err(_) => break true,
                    Ok(n) => {
                        let msg = SessionMsg::TunnelData { id, data: buf[..n].to_vec() };
                        if out.send(encode_msg(&msg)).await.is_err() {
                            break false;
                        }
                    }
                },
                d = rx.recv() => match d {
                    Some(d) => {
                        if w.write_all(&d).await.is_err() {
                            break true;
                        }
                    }
                    None => break false,
                },
            }
        };
        if local_end {
            map.lock().unwrap().remove(&id);
            let _ = out.send(encode_msg(&SessionMsg::TunnelClose { id })).await;
        }
        let _ = w.shutdown().await;
    })
}

/// Entrega `TunnelData` ao túnel. Se a fila encheu (o destino local não acompanha),
/// fecha o túnel em vez de travar a sessão.
pub(crate) async fn tunnel_data(map: &TunnelMap, id: u32, data: Vec<u8>, out: &mpsc::Sender<Vec<u8>>) {
    let overflow = {
        let mut g = map.lock().unwrap();
        match g.get(&id) {
            Some(t) => {
                if t.tx.try_send(data).is_err() {
                    g.remove(&id);
                    true
                } else {
                    false
                }
            }
            None => false,
        }
    };
    if overflow {
        warn!(id, "túnel sem vazão; fechando");
        let _ = out.send(encode_msg(&SessionMsg::TunnelClose { id })).await;
    }
}

/// `TunnelClose` do peer: solta o túnel (a task termina sozinha).
pub(crate) fn tunnel_close(map: &TunnelMap, id: u32) {
    map.lock().unwrap().remove(&id);
}

/// Derruba todos os túneis.
pub(crate) fn tunnels_clear(map: &TunnelMap) {
    let all: Vec<Tunnel> = map.lock().unwrap().drain().map(|(_, t)| t).collect();
    for t in all {
        if let Some(h) = t.task {
            h.abort();
        }
    }
}

// ---------------------------------------------------------------------------
// Host
// ---------------------------------------------------------------------------

/// O que a preparação do `sshd` já mexeu (para a limpeza saber o que desfazer).
#[derive(Default, Clone)]
struct Prov {
    marker: Option<String>,
    user: String,
    /// O `sshd` estava parado antes de nós iniciarmos.
    sshd_was_stopped: bool,
    /// A limpeza já rodou: passos ainda em andamento devem se desfazer sozinhos.
    cancelled: bool,
}

/// Resultado do pedido, devolvido ao loop da sessão pela task que o processou.
pub(crate) struct SupportDone {
    pub ok: bool,
    pub user: String,
    pub error: Option<String>,
}

/// Estado do acesso de suporte numa sessão do host.
pub(crate) struct HostSupport {
    tunnels: TunnelMap,
    state: Arc<StdMutex<Prov>>,
    pending: Option<JoinHandle<()>>,
    active: bool,
}

impl HostSupport {
    pub fn new() -> Self {
        Self { tunnels: new_tunnel_map(), state: Arc::new(StdMutex::new(Prov::default())), pending: None, active: false }
    }

    pub fn busy(&self) -> bool {
        self.active || self.pending.is_some()
    }

    /// `SupportRequest`: processa em segundo plano (aprovação e instalação demoram).
    #[allow(clippy::too_many_arguments)]
    pub fn request(
        &mut self,
        peer: PeerInfo,
        pubkey: String,
        policy: SupportPolicy,
        approver: Option<ApproveFn>,
        skip_provision: bool,
        done: mpsc::Sender<SupportDone>,
    ) {
        let state = self.state.clone();
        self.pending = Some(tokio::spawn(async move {
            info!(peer = %peer.name, "pedido de acesso de suporte");
            let r = run_request(&peer, &pubkey, policy, approver, skip_provision, state.clone()).await;
            let msg = match r {
                Ok(user) => SupportDone { ok: true, user, error: None },
                Err(e) => {
                    warn!(peer = %peer.name, error = %e, "acesso de suporte negado/falhou");
                    cleanup(&state).await;
                    SupportDone { ok: false, user: String::new(), error: Some(e) }
                }
            };
            let _ = done.send(msg).await;
        }));
    }

    /// O pedido terminou com sucesso.
    pub fn on_done(&mut self, ok: bool) {
        self.pending = None;
        self.active = ok;
        if ok {
            info!("acesso de suporte ATIVO");
        }
    }

    /// `TunnelOpen`: conecta no sshd local (`target`) e responde `TunnelOpened`.
    pub async fn tunnel_open(&mut self, id: u32, target: &str, out: &mpsc::Sender<Vec<u8>>) {
        let result: Result<(TcpStream, mpsc::Receiver<Vec<u8>>), String> = async {
            if !self.active {
                return Err("o acesso de suporte não está ativo".to_string());
            }
            {
                let g = self.tunnels.lock().unwrap();
                if g.len() >= MAX_TUNNELS {
                    return Err("túneis simultâneos demais".to_string());
                }
                if g.contains_key(&id) {
                    return Err("id de túnel já em uso".to_string());
                }
            }
            match tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(target)).await {
                Ok(Ok(s)) => {
                    let (tx, rx) = mpsc::channel::<Vec<u8>>(256);
                    self.tunnels.lock().unwrap().insert(id, Tunnel { tx, task: None });
                    Ok((s, rx))
                }
                Ok(Err(e)) => Err(format!("não foi possível conectar ao SSH do computador: {e}")),
                Err(_) => Err("tempo esgotado ao conectar ao SSH do computador".to_string()),
            }
        }
        .await;
        match result {
            Ok((stream, rx)) => {
                info!(id, "túnel de suporte aberto");
                let _ = out.send(encode_msg(&SessionMsg::TunnelOpened { id, error: None })).await;
                let h = spawn_pump(id, stream, rx, out.clone(), self.tunnels.clone());
                if let Some(t) = self.tunnels.lock().unwrap().get_mut(&id) {
                    t.task = Some(h);
                }
            }
            Err(e) => {
                warn!(id, error = %e, "túnel de suporte recusado");
                let _ = out.send(encode_msg(&SessionMsg::TunnelOpened { id, error: Some(e) })).await;
            }
        }
    }

    pub async fn tunnel_data(&self, id: u32, data: Vec<u8>, out: &mpsc::Sender<Vec<u8>>) {
        tunnel_data(&self.tunnels, id, data, out).await;
    }

    pub fn tunnel_close(&self, id: u32) {
        info!(id, "túnel de suporte fechado");
        tunnel_close(&self.tunnels, id);
    }

    /// Encerra tudo: túneis, pedido em andamento, chaves e estado do `sshd`.
    /// Devolve true se havia algo ativo/em andamento.
    pub async fn stop(&mut self) -> bool {
        let was = self.busy();
        tunnels_clear(&self.tunnels);
        if let Some(h) = self.pending.take() {
            h.abort();
        }
        cleanup(&self.state).await;
        if self.active {
            info!("acesso de suporte ENCERRADO");
        }
        self.active = false;
        was
    }
}

impl Drop for HostSupport {
    /// Rede de segurança: se a sessão foi cancelada sem passar por `stop`,
    /// desfaz o que ficou (numa thread, pois o runtime pode estar encerrando).
    fn drop(&mut self) {
        tunnels_clear(&self.tunnels);
        if let Some(h) = self.pending.take() {
            h.abort();
        }
        let snap = take_prov(&self.state);
        if snap.marker.is_some() || snap.sshd_was_stopped {
            let _ = std::thread::Builder::new().name("elo-suporte-limpeza".into()).spawn(move || cleanup_blocking(&snap));
        }
    }
}

fn take_prov(state: &Arc<StdMutex<Prov>>) -> Prov {
    let mut g = state.lock().unwrap();
    let snap = g.clone();
    *g = Prov { cancelled: true, ..Prov::default() };
    snap
}

async fn cleanup(state: &Arc<StdMutex<Prov>>) {
    let snap = take_prov(state);
    if snap.marker.is_none() && !snap.sshd_was_stopped {
        return;
    }
    let r = tokio::time::timeout(Duration::from_secs(40), tokio::task::spawn_blocking(move || cleanup_blocking(&snap))).await;
    if r.is_err() {
        warn!("limpeza do acesso de suporte demorou demais");
    }
}

async fn run_request(
    peer: &PeerInfo,
    pubkey: &str,
    policy: SupportPolicy,
    approver: Option<ApproveFn>,
    skip_provision: bool,
    state: Arc<StdMutex<Prov>>,
) -> Result<String, String> {
    if !skip_provision && !cfg!(windows) {
        return Err("só suportado no Windows".to_string());
    }
    let key = validate_pubkey(pubkey).map_err(|e| e.to_string())?;
    match policy {
        SupportPolicy::Disabled => return Err("O acesso de suporte está desativado neste computador.".to_string()),
        SupportPolicy::Allow => {}
        SupportPolicy::Ask => {
            let Some(ask) = approver else {
                return Err("O acesso de suporte não foi autorizado neste computador.".to_string());
            };
            let allowed = tokio::time::timeout(APPROVE_TIMEOUT, ask(peer.clone())).await.unwrap_or(false);
            if !allowed {
                return Err("O usuário não autorizou o acesso de suporte.".to_string());
            }
        }
    }
    if skip_provision {
        state.lock().unwrap().user = "teste".to_string();
        return Ok("teste".to_string());
    }
    let st = state.clone();
    let work = tokio::task::spawn_blocking(move || provision_blocking(&st, &key));
    match tokio::time::timeout(PROVISION_TIMEOUT, work).await {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => Err(format!("falha interna: {e}")),
        Err(_) => Err("tempo esgotado ao preparar o servidor SSH".to_string()),
    }
}

// ---- Windows: preparação e limpeza do sshd ----

fn is_cancelled(state: &Arc<StdMutex<Prov>>) -> bool {
    state.lock().unwrap().cancelled
}

fn provision_blocking(state: &Arc<StdMutex<Prov>>, key: &str) -> Result<String, String> {
    let user = console_user()?;
    let marker = format!("elo-suporte-{:016x}", rand::random::<u64>());
    {
        let mut g = state.lock().unwrap();
        if g.cancelled {
            return Err("cancelado".into());
        }
        g.user = user.clone();
        g.marker = Some(marker.clone());
    }

    // a. garante o serviço sshd (instala se preciso) e lembra se estava parado.
    let out = run_powershell(ENSURE_SSHD_PS1, &[]).map_err(|e| format!("falha ao executar o PowerShell: {e}"))?;
    if out.stdout.contains("ELO_NOT_ADMIN") {
        return Err(ERR_NEEDS_SERVICE.to_string());
    }
    if let Some(v) = out.stdout.lines().find_map(|l| l.trim().strip_prefix("ELO_WAS_RUNNING=")) {
        state.lock().unwrap().sshd_was_stopped = v.trim() == "0";
    }
    if !out.ok {
        return Err(format!("não foi possível instalar o servidor SSH: {}", tail(&out.stderr, &out.stdout)));
    }
    if is_cancelled(state) {
        return Err("cancelado".into());
    }

    // b. inicia o sshd e registra o PowerShell como shell padrão.
    let out = run_powershell(START_SSHD_PS1, &[]).map_err(|e| format!("falha ao executar o PowerShell: {e}"))?;
    if !out.ok {
        return Err(format!("não foi possível iniciar o servidor SSH: {}", tail(&out.stderr, &out.stdout)));
    }

    // c. autoriza a chave (com o marcador) para administradores e para o usuário do console.
    let mut parts = key.split_whitespace();
    let line = format!("{} {} {}", parts.next().unwrap_or(""), parts.next().unwrap_or(""), marker);
    let admin = admin_keys_path();
    add_key_line(&admin, &line).map_err(|e| format!("falha ao gravar {}: {e}", admin.display()))?;
    restrict_acl(&admin);
    let ufile = user_keys_path(&user);
    add_key_line(&ufile, &line).map_err(|e| format!("falha ao gravar {}: {e}", ufile.display()))?;
    if is_cancelled(state) {
        // A limpeza rodou enquanto gravávamos: desfaz o que acabou de entrar.
        let _ = remove_marker_line(&admin, &marker);
        let _ = remove_marker_line(&ufile, &marker);
        return Err("cancelado".into());
    }
    info!(%user, "chave de suporte autorizada");
    Ok(user)
}

fn cleanup_blocking(p: &Prov) {
    if let Some(marker) = &p.marker {
        let admin = admin_keys_path();
        if let Err(e) = remove_marker_line(&admin, marker) {
            warn!(error = %e, "falha ao remover a chave de suporte (administradores)");
        }
        if !p.user.is_empty() {
            let uf = user_keys_path(&p.user);
            if let Err(e) = remove_marker_line(&uf, marker) {
                warn!(error = %e, "falha ao remover a chave de suporte (usuário)");
            }
        }
        info!("chave de suporte removida");
    }
    if p.sshd_was_stopped {
        match run_powershell("Stop-Service -Name sshd -Force -ErrorAction SilentlyContinue", &[]) {
            Ok(_) => info!("sshd devolvido ao estado parado"),
            Err(e) => warn!(error = %e, "falha ao parar o sshd"),
        }
    }
}

fn program_data() -> PathBuf {
    PathBuf::from(std::env::var_os("ProgramData").unwrap_or_else(|| "C:\\ProgramData".into()))
}

fn admin_keys_path() -> PathBuf {
    program_data().join("ssh").join("administrators_authorized_keys")
}

fn user_keys_path(user: &str) -> PathBuf {
    let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
    PathBuf::from(format!("{drive}\\Users")).join(user).join(".ssh").join("authorized_keys")
}

fn add_key_line(path: &Path, line: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut cur = std::fs::read_to_string(path).unwrap_or_default();
    if !cur.is_empty() && !cur.ends_with('\n') {
        cur.push('\n');
    }
    cur.push_str(line);
    cur.push('\n');
    std::fs::write(path, cur)
}

/// Remove do arquivo as linhas que contêm `marker` (nada a fazer se não existir).
fn remove_marker_line(path: &Path, marker: &str) -> std::io::Result<()> {
    let cur = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let kept: Vec<&str> = cur.lines().filter(|l| !l.contains(marker)).collect();
    if kept.len() == cur.lines().count() {
        return Ok(());
    }
    let mut out = kept.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    std::fs::write(path, out)
}

fn restrict_acl(path: &Path) {
    let mut cmd = std::process::Command::new("icacls");
    cmd.arg(path).args(["/inheritance:r", "/grant", "*S-1-5-32-544:F", "/grant", "*S-1-5-18:F"]);
    no_window(&mut cmd);
    match cmd.output() {
        Ok(o) if o.status.success() => {}
        Ok(o) => warn!(stderr = %String::from_utf8_lossy(&o.stderr), "icacls falhou"),
        Err(e) => warn!(error = %e, "icacls indisponível"),
    }
}

#[cfg(windows)]
fn no_window(cmd: &mut std::process::Command) {
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
}

#[cfg(not(windows))]
fn no_window(_cmd: &mut std::process::Command) {}

struct PsOut {
    ok: bool,
    stdout: String,
    stderr: String,
}

fn tail(a: &str, b: &str) -> String {
    let t = if a.trim().is_empty() { b } else { a };
    let t = t.trim();
    let skip = t.chars().count().saturating_sub(300);
    t.chars().skip(skip).collect()
}

/// Roda um script PowerShell (arquivo temporário, janela oculta). Os scripts são
/// só ASCII; valores variáveis vão por variáveis de ambiente, nunca interpolados.
fn run_powershell(script: &str, envs: &[(&str, &str)]) -> std::io::Result<PsOut> {
    let path = std::env::temp_dir().join(format!("elo-suporte-{:016x}.ps1", rand::random::<u64>()));
    std::fs::write(&path, script)?;
    let mut cmd = std::process::Command::new("powershell.exe");
    cmd.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"]).arg(&path);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    no_window(&mut cmd);
    let out = cmd.output();
    let _ = std::fs::remove_file(&path);
    let out = out?;
    Ok(PsOut {
        ok: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

const ENSURE_SSHD_PS1: &str = r#"
$ErrorActionPreference = 'Stop'
$id = [Security.Principal.WindowsIdentity]::GetCurrent()
$admin = ([Security.Principal.WindowsPrincipal]$id).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
if (-not $admin -and $id.User.Value -ne 'S-1-5-18') { Write-Output 'ELO_NOT_ADMIN'; exit 3 }
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
function Get-Sshd { Get-Service -Name sshd -ErrorAction SilentlyContinue }
$svc = Get-Sshd
if (-not $svc) {
  try { Add-WindowsCapability -Online -Name 'OpenSSH.Server~~~~0.0.1.0' | Out-Null } catch { }
  $svc = Get-Sshd
}
if (-not $svc) {
  $pkg = 'OpenSSH-Win32.zip'
  if ([Environment]::Is64BitOperatingSystem) { $pkg = 'OpenSSH-Win64.zip' }
  $rel = Invoke-RestMethod -UseBasicParsing -Uri 'https://api.github.com/repos/PowerShell/Win32-OpenSSH/releases/latest' -Headers @{ 'User-Agent' = 'elo' }
  $asset = $rel.assets | Where-Object { $_.name -eq $pkg } | Select-Object -First 1
  if (-not $asset) { throw 'pacote do OpenSSH nao encontrado' }
  $zip = Join-Path $env:TEMP $pkg
  Invoke-WebRequest -UseBasicParsing -Uri $asset.browser_download_url -OutFile $zip
  Expand-Archive -Path $zip -DestinationPath $env:ProgramFiles -Force
  Remove-Item $zip -Force -ErrorAction SilentlyContinue
  $dir = Join-Path $env:ProgramFiles ($pkg -replace '\.zip$', '')
  & powershell.exe -NoProfile -ExecutionPolicy Bypass -File (Join-Path $dir 'install-sshd.ps1')
  $svc = Get-Sshd
}
if (-not $svc) { throw 'servidor SSH nao instalado' }
if ($svc.Status -eq 'Running') { Write-Output 'ELO_WAS_RUNNING=1' } else { Write-Output 'ELO_WAS_RUNNING=0' }
"#;

const START_SSHD_PS1: &str = r#"
$ErrorActionPreference = 'Stop'
New-Item -Path 'HKLM:\SOFTWARE\OpenSSH' -Force | Out-Null
$ps = (Get-Command powershell.exe).Source
New-ItemProperty -Path 'HKLM:\SOFTWARE\OpenSSH' -Name DefaultShell -Value $ps -PropertyType String -Force | Out-Null
$svc = Get-Service -Name sshd
if ($svc.Status -ne 'Running') { Start-Service -Name sshd }
"#;

/// Usuário logado no console (a conta SSH de destino).
#[cfg(windows)]
fn console_user() -> Result<String, String> {
    use windows::core::PWSTR;
    use windows::Win32::System::RemoteDesktop::{
        WTSFreeMemory, WTSGetActiveConsoleSessionId, WTSQuerySessionInformationW, WTSUserName, WTS_CURRENT_SERVER_HANDLE,
    };
    const NO_SESSION: &str = "nenhum usuário está logado no console deste computador";
    unsafe {
        let sid = WTSGetActiveConsoleSessionId();
        if sid == 0xFFFF_FFFF {
            return Err(NO_SESSION.to_string());
        }
        let mut buf = PWSTR::null();
        let mut len = 0u32;
        WTSQuerySessionInformationW(WTS_CURRENT_SERVER_HANDLE, sid, WTSUserName, &mut buf, &mut len)
            .map_err(|e| format!("não foi possível identificar o usuário do console: {e}"))?;
        let name = buf.to_string().unwrap_or_default();
        WTSFreeMemory(buf.0 as *mut _);
        if name.trim().is_empty() {
            return Err(NO_SESSION.to_string());
        }
        Ok(name)
    }
}

#[cfg(not(windows))]
fn console_user() -> Result<String, String> {
    Err("só suportado no Windows".to_string())
}

// ---------------------------------------------------------------------------
// Controlador
// ---------------------------------------------------------------------------

struct Reply {
    ok: bool,
    user: String,
    error: Option<String>,
}

#[derive(Default)]
struct Info {
    active: bool,
    user: String,
    port: u16,
}

/// Estado do acesso de suporte no lado do controlador (compartilhado entre o
/// handle e o loop de leitura da sessão).
pub(crate) struct CtlSupport {
    out: mpsc::Sender<Vec<u8>>,
    ev: mpsc::Sender<ControllerEvent>,
    tunnels: TunnelMap,
    pending_reply: StdMutex<Option<oneshot::Sender<Reply>>>,
    pending_open: StdMutex<HashMap<u32, oneshot::Sender<Option<String>>>>,
    next_id: AtomicU32,
    listener: StdMutex<Option<JoinHandle<()>>>,
    info: StdMutex<Info>,
}

impl CtlSupport {
    pub fn new(out: mpsc::Sender<Vec<u8>>, ev: mpsc::Sender<ControllerEvent>) -> Arc<Self> {
        Arc::new(Self {
            out,
            ev,
            tunnels: new_tunnel_map(),
            pending_reply: StdMutex::new(None),
            pending_open: StdMutex::new(HashMap::new()),
            next_id: AtomicU32::new(1),
            listener: StdMutex::new(None),
            info: StdMutex::new(Info::default()),
        })
    }

    async fn emit_state(&self, error: Option<String>) {
        let (active, user, port) = {
            let i = self.info.lock().unwrap();
            (i.active, i.user.clone(), i.port)
        };
        let _ = self.ev.send(ControllerEvent::SupportState { active, user, port, error }).await;
    }

    /// Mensagens do host relacionadas ao suporte (chamado pelo loop de leitura).
    pub async fn on_msg(&self, msg: SessionMsg) {
        match msg {
            SessionMsg::SupportReply { ok, user, error } => {
                let tx = self.pending_reply.lock().unwrap().take();
                match tx {
                    Some(tx) => {
                        let _ = tx.send(Reply { ok, user, error });
                    }
                    None => warn!("SupportReply inesperado"),
                }
            }
            SessionMsg::TunnelOpened { id, error } => {
                if let Some(tx) = self.pending_open.lock().unwrap().remove(&id) {
                    let _ = tx.send(error);
                }
            }
            SessionMsg::TunnelData { id, data } => tunnel_data(&self.tunnels, id, data, &self.out).await,
            SessionMsg::TunnelClose { id } => tunnel_close(&self.tunnels, id),
            _ => {}
        }
    }

    /// Fim da sessão: para o listener e derruba os túneis.
    pub fn shutdown(&self) {
        if let Some(h) = self.listener.lock().unwrap().take() {
            h.abort();
        }
        tunnels_clear(&self.tunnels);
        self.pending_open.lock().unwrap().clear();
        self.pending_reply.lock().unwrap().take();
        let mut i = self.info.lock().unwrap();
        i.active = false;
        i.port = 0;
    }

    pub async fn request(&self, pubkey: &str) -> Result<String> {
        let key = validate_pubkey(pubkey)?;
        let (tx, rx) = oneshot::channel();
        {
            let mut g = self.pending_reply.lock().unwrap();
            if g.is_some() {
                bail!("já existe um pedido de suporte em andamento");
            }
            *g = Some(tx);
        }
        if self.out.send(encode_msg(&SessionMsg::SupportRequest { pubkey: key })).await.is_err() {
            self.pending_reply.lock().unwrap().take();
            bail!("sessão encerrada");
        }
        let reply = match tokio::time::timeout(REPLY_TIMEOUT, rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => bail!("sessão encerrada antes da resposta do host"),
            Err(_) => {
                self.pending_reply.lock().unwrap().take();
                bail!("o host não respondeu ao pedido de suporte a tempo");
            }
        };
        if reply.ok {
            {
                let mut i = self.info.lock().unwrap();
                i.active = true;
                i.user = reply.user.clone();
            }
            self.emit_state(None).await;
            Ok(reply.user)
        } else {
            let e = reply.error.unwrap_or_else(|| "o host recusou o acesso de suporte".to_string());
            self.emit_state(Some(e.clone())).await;
            bail!("{e}")
        }
    }

    pub async fn listen(self: &Arc<Self>, bind: SocketAddr) -> Result<SocketAddr> {
        if !self.info.lock().unwrap().active {
            bail!("o acesso de suporte não está ativo (chame support_request antes)");
        }
        if !bind.ip().is_loopback() {
            bail!("o túnel de suporte só pode escutar em endereço local (127.0.0.1)");
        }
        let listener = TcpListener::bind(bind).await?;
        let addr = listener.local_addr()?;
        let me = self.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else { break };
                let _ = stream.set_nodelay(true);
                let me = me.clone();
                tokio::spawn(async move { me.serve_conn(stream).await });
            }
        });
        if let Some(old) = self.listener.lock().unwrap().replace(task) {
            old.abort();
        }
        self.info.lock().unwrap().port = addr.port();
        info!(%addr, "listener do túnel de suporte");
        self.emit_state(None).await;
        Ok(addr)
    }

    async fn serve_conn(&self, stream: TcpStream) {
        if self.tunnels.lock().unwrap().len() >= MAX_TUNNELS {
            warn!("túneis simultâneos demais; conexão recusada");
            return;
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel::<Vec<u8>>(256);
        let (otx, orx) = oneshot::channel();
        // Registra antes de pedir: o primeiro TunnelData pode chegar logo após o TunnelOpened.
        self.tunnels.lock().unwrap().insert(id, Tunnel { tx, task: None });
        self.pending_open.lock().unwrap().insert(id, otx);
        if self.out.send(encode_msg(&SessionMsg::TunnelOpen { id })).await.is_err() {
            tunnel_close(&self.tunnels, id);
            return;
        }
        match tokio::time::timeout(Duration::from_secs(15), orx).await {
            Ok(Ok(None)) => {
                let h = spawn_pump(id, stream, rx, self.out.clone(), self.tunnels.clone());
                if let Some(t) = self.tunnels.lock().unwrap().get_mut(&id) {
                    t.task = Some(h);
                }
            }
            Ok(Ok(Some(e))) => {
                warn!(id, error = %e, "host recusou o túnel");
                tunnel_close(&self.tunnels, id);
            }
            _ => {
                self.pending_open.lock().unwrap().remove(&id);
                tunnel_close(&self.tunnels, id);
                let _ = self.out.send(encode_msg(&SessionMsg::TunnelClose { id })).await;
            }
        }
    }

    pub async fn stop(&self) {
        let _ = self.out.send(encode_msg(&SessionMsg::SupportStop)).await;
        self.shutdown();
        self.emit_state(None).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pubkey_validation() {
        let ok = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIABC claude@pc";
        assert_eq!(validate_pubkey(ok).unwrap(), "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIABC");
        assert!(validate_pubkey("  ssh-rsa AAAAB3NzaC1yc2E=  \n").is_ok());
        assert!(validate_pubkey("ecdsa-sha2-nistp256 AAAAE2VjZHNh").is_ok());
        assert!(validate_pubkey("").is_err());
        assert!(validate_pubkey("ssh-ed25519").is_err());
        assert!(validate_pubkey("ssh-dss AAAA").is_err());
        assert!(validate_pubkey("ssh-ed25519 AAAA\nssh-rsa BBBB").is_err());
        assert!(validate_pubkey("command=\"x\" ssh-ed25519 AAAA").is_err());
        assert!(validate_pubkey("ssh-ed25519 AA$AA").is_err());
        assert!(validate_pubkey(&format!("ssh-ed25519 {}", "A".repeat(16 * 1024))).is_err());
    }

    #[test]
    fn marker_lines_are_removed_only() {
        let d = std::env::temp_dir().join(format!("elo-sup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let f = d.join("sub").join("keys");
        add_key_line(&f, "ssh-ed25519 AAA outra").unwrap();
        add_key_line(&f, "ssh-ed25519 BBB elo-suporte-1").unwrap();
        add_key_line(&f, "ssh-rsa CCC elo-suporte-2").unwrap();
        remove_marker_line(&f, "elo-suporte-1").unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "ssh-ed25519 AAA outra\nssh-rsa CCC elo-suporte-2\n");
        remove_marker_line(&f, "elo-suporte-2").unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "ssh-ed25519 AAA outra\n");
        remove_marker_line(&d.join("nao-existe"), "x").unwrap();
        let _ = std::fs::remove_dir_all(&d);
    }
}
