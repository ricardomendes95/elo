//! Acesso de suporte por SSH, lado do controlador: gera/reaproveita a chave
//! local, pede ao host (que precisa aprovar), abre o túnel em 127.0.0.1 e
//! mostra o comando `ssh` pronto. Enquanto ativo, grava
//! `%LOCALAPPDATA%\elo\suporte.json` para ferramentas (ex.: Claude Code no
//! WSL) descobrirem como conectar.

use std::path::{Path, PathBuf};
use std::sync::mpsc as smpsc;
use std::time::Instant;

use eframe::egui;
use elo_client_core::controller::ControllerHandle;

use crate::theme::{self, Palette};

/// Nome do par de chaves em `%USERPROFILE%\.ssh`.
const KEY_NAME: &str = "elo_suporte";
/// Porta local preferida do túnel; ocupada, o sistema escolhe outra.
const PREFERRED_PORT: u16 = 2222;

// ---------------------------------------------------------------------------
// Funções puras e de arquivo
// ---------------------------------------------------------------------------

/// `%USERPROFILE%\.ssh\elo_suporte`.
pub fn key_path() -> Option<PathBuf> {
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
    Some(PathBuf::from(home).join(".ssh").join(KEY_NAME))
}

/// `%LOCALAPPDATA%\elo\suporte.json`.
pub fn state_file() -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("share")))?;
    Some(base.join("elo").join("suporte.json"))
}

/// Comando pronto para colar no terminal.
pub fn ssh_command(key: &Path, port: u16, user: &str) -> String {
    format!("ssh -i \"{}\" -p {port} {user}@127.0.0.1", key.display())
}

/// Instante atual em ISO-8601 (UTC), ex.: `2026-12-18T14:03:09Z`.
pub fn iso_now() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    format!("{}T{:02}:{:02}:{:02}Z", crate::civil_date(secs), (secs % 86_400) / 3600, (secs % 3600) / 60, secs % 60)
}

/// Conteúdo de `suporte.json`.
pub fn state_json(port: u16, user: &str, key: &Path, host: &str, since: &str) -> String {
    serde_json::to_string_pretty(&serde_json::json!({
        "port": port,
        "user": user,
        "key": key.display().to_string(),
        "host": host,
        "since": since,
    }))
    .unwrap_or_default()
}

/// Esconde a janela do console ao rodar ferramentas (Windows).
fn no_window(cmd: &mut std::process::Command) -> &mut std::process::Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000) // CREATE_NO_WINDOW
    }
    #[cfg(not(windows))]
    {
        cmd
    }
}

/// Procura o `ssh-keygen` do Cliente OpenSSH do Windows (ou do PATH).
fn find_keygen() -> Option<PathBuf> {
    let exe = if cfg!(windows) { "ssh-keygen.exe" } else { "ssh-keygen" };
    let mut cands: Vec<PathBuf> = Vec::new();
    if let Some(root) = std::env::var_os("SystemRoot").or_else(|| std::env::var_os("windir")) {
        let root = PathBuf::from(root);
        cands.push(root.join("System32").join("OpenSSH").join(exe));
        // Elo de 32 bits no Windows de 64: o System32 é redirecionado.
        cands.push(root.join("Sysnative").join("OpenSSH").join(exe));
    }
    cands.push(PathBuf::from(r"C:\Windows\System32\OpenSSH").join(exe));
    if let Some(path) = std::env::var_os("PATH") {
        cands.extend(std::env::split_paths(&path).map(|d| d.join(exe)));
    }
    cands.into_iter().find(|p| p.is_file())
}

const ERR_NO_KEYGEN: &str = "Não encontrei o ssh-keygen. Instale o \"Cliente OpenSSH\" do Windows (Configurações → Aplicativos → Recursos opcionais) e tente de novo.";

/// Garante a chave local (reaproveita se existir) e devolve o caminho da
/// privada e a linha da chave pública.
pub fn ensure_key() -> Result<(PathBuf, String), String> {
    let key = key_path().ok_or("Não consegui descobrir a pasta do usuário (USERPROFILE).")?;
    let pub_path = PathBuf::from(format!("{}.pub", key.display()));
    if !key.is_file() {
        let keygen = find_keygen().ok_or(ERR_NO_KEYGEN)?;
        if let Some(dir) = key.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("Não consegui criar a pasta {}: {e}", dir.display()))?;
        }
        let _ = std::fs::remove_file(&pub_path);
        let out = no_window(std::process::Command::new(&keygen).args(["-t", "ed25519"]))
            .arg("-N")
            .arg("")
            .args(["-C", "elo-suporte", "-f"])
            .arg(&key)
            .arg("-q")
            .output()
            .map_err(|e| format!("Não consegui rodar o ssh-keygen: {e}"))?;
        if !out.status.success() {
            return Err(format!("O ssh-keygen falhou: {}", String::from_utf8_lossy(&out.stderr).trim()));
        }
    }
    if !pub_path.is_file() {
        // Privada sem pública: deriva a pública.
        let keygen = find_keygen().ok_or(ERR_NO_KEYGEN)?;
        let out = no_window(std::process::Command::new(&keygen).arg("-y").arg("-f").arg(&key))
            .output()
            .map_err(|e| format!("Não consegui rodar o ssh-keygen: {e}"))?;
        if !out.status.success() {
            return Err(format!("Não consegui ler a chave {}: {}", key.display(), String::from_utf8_lossy(&out.stderr).trim()));
        }
        std::fs::write(&pub_path, &out.stdout).map_err(|e| format!("Não consegui gravar {}: {e}", pub_path.display()))?;
    }
    let pubkey = std::fs::read_to_string(&pub_path)
        .map_err(|e| format!("Não consegui ler {}: {e}", pub_path.display()))?
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if !pubkey.starts_with("ssh-") {
        return Err(format!("A chave pública {} não parece válida.", pub_path.display()));
    }
    Ok((key, pubkey))
}

// ---------------------------------------------------------------------------
// Estado e interface
// ---------------------------------------------------------------------------

pub enum Phase {
    Idle,
    /// Pedido enviado: aguardando aprovação e preparação do SSH no host.
    Starting(Instant),
    Active { user: String, port: u16, key: PathBuf },
    Failed(String),
}

enum Done {
    Ready { user: String, port: u16, key: PathBuf },
    Failed(String),
}

pub struct SupportUi {
    pub phase: Phase,
    /// O painel está aberto.
    pub open: bool,
    tx: smpsc::Sender<Done>,
    rx: smpsc::Receiver<Done>,
    /// Gravamos o `suporte.json` e ainda não apagamos.
    wrote_file: bool,
    /// Rótulo da sessão (nome do computador remoto) para o `suporte.json`.
    label: String,
    since: String,
}

impl Default for SupportUi {
    fn default() -> Self {
        let (tx, rx) = smpsc::channel();
        SupportUi { phase: Phase::Idle, open: false, tx, rx, wrote_file: false, label: String::new(), since: String::new() }
    }
}

impl Drop for SupportUi {
    fn drop(&mut self) {
        self.remove_file();
    }
}

impl SupportUi {
    pub fn is_idle(&self) -> bool {
        matches!(self.phase, Phase::Idle | Phase::Failed(_))
    }

    /// Dispara o fluxo: chave → pedido ao host → listener local.
    pub fn start(&mut self, rt: &tokio::runtime::Runtime, handle: ControllerHandle, label: String, ctx: &egui::Context) {
        self.phase = Phase::Starting(Instant::now());
        self.open = true;
        // Para o `suporte.json`, gravado quando o túnel ficar pronto.
        self.label = label;
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        rt.spawn(async move {
            let res = async {
                // Geração da chave roda um processo: fora da thread async.
                let (key, pubkey) = tokio::task::spawn_blocking(ensure_key).await.map_err(|e| e.to_string())??;
                let user = handle.support_request(&pubkey).await.map_err(|e| format!("{e:#}"))?;
                let preferred = std::net::SocketAddr::from(([127, 0, 0, 1], PREFERRED_PORT));
                let any = std::net::SocketAddr::from(([127, 0, 0, 1], 0));
                let addr = match handle.support_listen(preferred).await {
                    Ok(a) => a,
                    Err(_) => handle.support_listen(any).await.map_err(|e| format!("Não consegui abrir a porta local do túnel: {e:#}"))?,
                };
                Ok::<_, String>((user, addr.port(), key))
            }
            .await;
            let _ = tx.send(match res {
                Ok((user, port, key)) => Done::Ready { user, port, key },
                Err(e) => Done::Failed(e),
            });
            ctx.request_repaint();
        });
    }

    /// Recolhe o resultado do fluxo de início; devolve toasts (texto, é erro?).
    pub fn poll(&mut self) -> Vec<(String, bool)> {
        let mut toasts = Vec::new();
        while let Ok(done) = self.rx.try_recv() {
            match done {
                Done::Ready { user, port, key } => {
                    self.since = iso_now();
                    self.write_file(port, &user, &key);
                    toasts.push(("Acesso de suporte (SSH) ativo.".to_string(), false));
                    self.phase = Phase::Active { user, port, key };
                    self.open = true;
                }
                Done::Failed(e) => {
                    toasts.push((format!("Acesso de suporte: {e}"), true));
                    self.phase = Phase::Failed(e);
                    self.open = true;
                }
            }
        }
        toasts
    }

    /// `ControllerEvent::SupportState` vindo do host.
    pub fn on_state(&mut self, active: bool, user: &str, port: u16, error: Option<String>) -> Vec<(String, bool)> {
        let mut toasts = Vec::new();
        if active {
            // Atualiza o que o host informou (porta real do túnel).
            let mut rewrite = None;
            if let Phase::Active { user: u, port: p, key } = &mut self.phase {
                if port != 0 && port != *p {
                    *p = port;
                }
                if !user.is_empty() {
                    *u = user.to_string();
                }
                rewrite = Some((*p, u.clone(), key.clone()));
            }
            if let Some((p, u, k)) = rewrite {
                self.write_file(p, &u, &k);
            }
            if let Some(e) = error {
                toasts.push((format!("Acesso de suporte: {e}"), true));
            }
            return toasts;
        }
        match (&self.phase, error) {
            (Phase::Starting(_) | Phase::Active { .. }, Some(e)) => {
                toasts.push((format!("Acesso de suporte: {e}"), true));
                self.phase = Phase::Failed(e);
                self.remove_file();
            }
            (Phase::Active { .. }, None) => {
                toasts.push(("Acesso de suporte encerrado.".to_string(), false));
                self.phase = Phase::Idle;
                self.remove_file();
            }
            _ => {}
        }
        toasts
    }

    /// Botão "Encerrar acesso de suporte".
    pub fn stop(&mut self, rt: &tokio::runtime::Runtime, handle: ControllerHandle) {
        self.phase = Phase::Idle;
        self.open = false;
        self.remove_file();
        rt.spawn(async move { handle.support_stop().await });
    }

    fn write_file(&mut self, port: u16, user: &str, key: &Path) {
        let Some(path) = state_file() else { return };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        match std::fs::write(&path, state_json(port, user, key, &self.label, &self.since)) {
            Ok(()) => self.wrote_file = true,
            Err(e) => tracing::warn!(error = %e, "não consegui gravar suporte.json"),
        }
    }

    /// Apaga o `suporte.json` (fim do acesso, da sessão ou do app).
    pub fn remove_file(&mut self) {
        if std::mem::take(&mut self.wrote_file) {
            if let Some(path) = state_file() {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    /// Painel do acesso de suporte. Devolve toasts (texto, é erro?).
    pub fn panel(&mut self, ctx: &egui::Context, pal: &Palette, rt: &tokio::runtime::Runtime, handle: &ControllerHandle, label: &str) -> Vec<(String, bool)> {
        let mut toasts = Vec::new();
        if !self.open {
            return toasts;
        }
        let mut open = true;
        let mut stop = false;
        let mut retry = false;
        egui::Window::new("Acesso de suporte (SSH)")
            .open(&mut open)
            .collapsible(false)
            .default_width(460.0)
            .anchor(egui::Align2::RIGHT_TOP, [-16.0, 56.0])
            .show(ctx, |ui| match &self.phase {
                Phase::Idle => {
                    ui.label("Nenhum acesso de suporte ativo.");
                }
                Phase::Starting(since) => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Aguardando aprovação e preparação do SSH no outro computador…");
                    });
                    ui.label(egui::RichText::new(format!("{} s (pode levar até 3 minutos)", since.elapsed().as_secs())).small().color(pal.muted));
                    ctx.request_repaint_after(std::time::Duration::from_millis(500));
                }
                Phase::Active { user, port, key } => {
                    ui.label(egui::RichText::new("Acesso ativo até o fim da sessão.").color(pal.accent_text));
                    ui.add_space(4.0);
                    ui.label(format!("Usuário: {user}   ·   Porta local: {port}"));
                    ui.add_space(4.0);
                    ui.label(egui::RichText::new("Comando para conectar:").small().color(pal.muted));
                    let mut cmd = ssh_command(key, *port, user);
                    ui.add(egui::TextEdit::multiline(&mut cmd).font(egui::TextStyle::Monospace).desired_width(f32::INFINITY).desired_rows(2));
                    ui.horizontal(|ui| {
                        if ui.button("Copiar").on_hover_text("Copia o comando ssh").clicked() {
                            ui.output_mut(|o| o.copied_text = ssh_command(key, *port, user));
                            toasts.push(("Comando copiado.".to_string(), false));
                        }
                        if theme::danger_button(ui, pal, "Encerrar acesso de suporte").clicked() {
                            stop = true;
                        }
                    });
                    ui.label(
                        egui::RichText::new(format!("Para ferramentas no WSL, os dados também ficam em %LOCALAPPDATA%\\elo\\suporte.json ({label})."))
                            .small()
                            .color(pal.muted),
                    );
                }
                Phase::Failed(e) => {
                    ui.colored_label(pal.danger, e);
                    ui.add_space(6.0);
                    if ui.button("Tentar de novo").clicked() {
                        retry = true;
                    }
                }
            });
        if !open {
            self.open = false;
        }
        if stop {
            self.stop(rt, handle.clone());
            toasts.push(("Acesso de suporte encerrado.".to_string(), false));
        }
        if retry {
            self.start(rt, handle.clone(), label.to_string(), ctx);
        }
        toasts
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_has_key_port_and_user() {
        let c = ssh_command(Path::new("/home/ana/.ssh/elo_suporte"), 2222, "ana");
        assert_eq!(c, "ssh -i \"/home/ana/.ssh/elo_suporte\" -p 2222 ana@127.0.0.1");
    }

    #[test]
    fn state_json_has_all_fields() {
        let j = state_json(2222, "ana", Path::new("k"), "PC da Ana", "2026-01-02T03:04:05Z");
        let v: serde_json::Value = serde_json::from_str(&j).unwrap();
        assert_eq!(v["port"], 2222);
        assert_eq!(v["user"], "ana");
        assert_eq!(v["key"], "k");
        assert_eq!(v["host"], "PC da Ana");
        assert_eq!(v["since"], "2026-01-02T03:04:05Z");
    }

    #[test]
    fn iso_now_is_iso8601_utc() {
        let t = iso_now();
        assert_eq!(t.len(), 20);
        assert!(t.ends_with('Z') && t.as_bytes()[10] == b'T');
    }
}
