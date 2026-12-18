//! Clipboard sync for a session (text and file lists). A background thread polls
//! the local clipboard; local changes are sent to the peer, and what is received
//! from the peer is applied locally (without echoing it back).

#![cfg_attr(not(feature = "clipboard"), allow(unused_imports, dead_code))]

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc as smpsc, Arc};
use std::time::Duration;

use elo_protocol::{encode_msg, SessionMsg, TransferId};
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc;

use crate::transfer::CHUNK;

/// Largest clipboard text we sync (bytes).
const MAX_TEXT: usize = 1024 * 1024;

/// Soma máxima (bytes) dos arquivos de uma cópia que enviamos ao peer.
pub const MAX_FILES_BYTES: u64 = 512 * 1024 * 1024;

/// O que a área de transferência local produziu.
#[derive(Debug, Clone)]
pub enum ClipOut {
    Text(String),
    /// Arquivos copiados localmente (só os regulares; pastas já foram descartadas).
    Files(Vec<PathBuf>),
    /// Aviso para a UI (pasta pulada, limite excedido…).
    Notice(String),
}

enum SetCmd {
    Text(String),
    Files(Vec<PathBuf>),
}

pub struct ClipboardBridge {
    set_tx: smpsc::Sender<SetCmd>,
    stop: Arc<AtomicBool>,
}

impl ClipboardBridge {
    /// Start watching the local clipboard. Local changes are sent to `out`.
    /// `watch_files` liga também a detecção de arquivos copiados.
    /// Returns `None` when no clipboard is available (e.g. headless).
    ///
    /// Without the `clipboard` feature (Android) this always returns `None`;
    /// the app syncs text through the raw `Clipboard` events instead.
    #[cfg(not(feature = "clipboard"))]
    pub fn start(_out: mpsc::Sender<ClipOut>, _watch_files: bool) -> Option<Self> {
        None
    }

    #[cfg(feature = "clipboard")]
    pub fn start(out: mpsc::Sender<ClipOut>, watch_files: bool) -> Option<Self> {
        let (set_tx, set_rx) = smpsc::channel::<SetCmd>();
        let (ready_tx, ready_rx) = smpsc::channel::<bool>();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        std::thread::Builder::new()
            .name("elo-clipboard".into())
            .spawn(move || {
                let mut cb = match arboard::Clipboard::new() {
                    Ok(c) => c,
                    Err(_) => {
                        let _ = ready_tx.send(false);
                        return;
                    }
                };
                let _ = ready_tx.send(true);
                // Don't push whatever was already copied before the session.
                let mut last = cb.get_text().unwrap_or_default();
                let mut last_files: Vec<PathBuf> = if watch_files { cb.get().file_list().unwrap_or_default() } else { Vec::new() };
                while !stop2.load(Ordering::Relaxed) {
                    while let Ok(cmd) = set_rx.try_recv() {
                        match cmd {
                            SetCmd::Text(text) => {
                                if cb.set_text(text.clone()).is_ok() {
                                    last = text;
                                }
                            }
                            SetCmd::Files(list) => {
                                if cb.set().file_list(&list).is_ok() {
                                    // Guarda o que o sistema devolve (pode normalizar
                                    // os caminhos) para não ecoar de volta ao peer.
                                    last_files = cb.get().file_list().unwrap_or(list);
                                    last = cb.get_text().unwrap_or_default();
                                }
                            }
                        }
                    }
                    if watch_files {
                        if let Ok(list) = cb.get().file_list() {
                            if !list.is_empty() && list != last_files {
                                last_files = list.clone();
                                // O texto que acompanha a cópia de arquivos não é enviado.
                                last = cb.get_text().unwrap_or_default();
                                let (ok, notices) = filter_files(&list);
                                for n in notices {
                                    if out.blocking_send(ClipOut::Notice(n)).is_err() {
                                        return;
                                    }
                                }
                                if !ok.is_empty() && out.blocking_send(ClipOut::Files(ok)).is_err() {
                                    return;
                                }
                            }
                        }
                    }
                    if let Ok(t) = cb.get_text() {
                        if t != last && !t.is_empty() && t.len() <= MAX_TEXT {
                            last = t.clone();
                            if out.blocking_send(ClipOut::Text(t)).is_err() {
                                break;
                            }
                        }
                    }
                    std::thread::sleep(Duration::from_millis(500));
                }
            })
            .ok()?;
        match ready_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(true) => Some(Self { set_tx, stop }),
            _ => None,
        }
    }

    /// Apply text received from the peer to the local clipboard.
    pub fn set(&self, text: String) {
        if text.len() <= MAX_TEXT {
            let _ = self.set_tx.send(SetCmd::Text(text));
        }
    }

    /// Coloca arquivos recebidos do peer na área de transferência local como
    /// lista de arquivos (Ctrl+V no Explorer os copia).
    pub fn set_files(&self, files: Vec<PathBuf>) {
        if !files.is_empty() {
            let _ = self.set_tx.send(SetCmd::Files(files));
        }
    }
}

impl Drop for ClipboardBridge {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Mantém só os arquivos regulares e confere o limite total. Devolve a lista a
/// enviar (vazia se estourou o limite) e os avisos para a UI.
fn filter_files(list: &[PathBuf]) -> (Vec<PathBuf>, Vec<String>) {
    let mut ok = Vec::new();
    let mut notices = Vec::new();
    let mut total = 0u64;
    for p in list {
        let label = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.display().to_string());
        match std::fs::metadata(p) {
            Ok(m) if m.is_file() => {
                total += m.len();
                ok.push(p.clone());
            }
            Ok(m) if m.is_dir() => notices.push(format!("Pasta ignorada (só arquivos são enviados): {label}")),
            Ok(_) => notices.push(format!("Item ignorado: {label}")),
            Err(_) => notices.push(format!("Não foi possível ler: {label}")),
        }
    }
    if total > MAX_FILES_BYTES {
        notices.push(format!(
            "Arquivos grandes demais para colar ({} MiB; o limite é {} MiB por cópia).",
            total / (1024 * 1024),
            MAX_FILES_BYTES / (1024 * 1024)
        ));
        ok.clear();
    }
    (ok, notices)
}

/// Andamento do envio de uma cópia de arquivos, para a UI.
#[derive(Debug, Clone)]
pub enum ClipProgress {
    Sending { count: usize, bytes: u64 },
    Sent { count: usize },
    Notice(String),
}

/// Ids de transferência das cópias de arquivos (faixa alta, sequencial), para não
/// colidir com os ids que a UI usa em `send_file`.
static NEXT_CLIP_ID: AtomicU32 = AtomicU32::new(0x4000_0000);

/// Envia os arquivos com `FileOffer`/`FileChunk`/`FileDone` (lendo em pedaços, sem
/// carregar tudo na memória) e depois `ClipboardFiles { ids }`.
pub async fn send_files(out: &mpsc::Sender<Vec<u8>>, paths: Vec<PathBuf>, emit: &mut (dyn FnMut(ClipProgress) + Send)) {
    // Confere de novo (os arquivos podem ter mudado desde a detecção).
    let (paths, notices) = filter_files(&paths);
    for n in notices {
        emit(ClipProgress::Notice(n));
    }
    if paths.is_empty() {
        return;
    }
    let mut total = 0u64;
    for p in &paths {
        total += tokio::fs::metadata(p).await.map(|m| m.len()).unwrap_or(0);
    }
    emit(ClipProgress::Sending { count: paths.len(), bytes: total });

    let mut ids: Vec<TransferId> = Vec::new();
    for p in paths {
        let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "arquivo".into());
        match send_one(out, &p, &name).await {
            Ok(Some(id)) => ids.push(id),
            Ok(None) => return, // sessão encerrada
            Err(e) => emit(ClipProgress::Notice(format!("Falha ao enviar {name}: {e}"))),
        }
    }
    if ids.is_empty() {
        return;
    }
    let count = ids.len();
    if out.send(encode_msg(&SessionMsg::ClipboardFiles { ids })).await.is_ok() {
        emit(ClipProgress::Sent { count });
    }
}

/// `Ok(Some(id))` enviado; `Ok(None)` canal de saída fechado; `Err` falha local de leitura.
async fn send_one(out: &mpsc::Sender<Vec<u8>>, path: &std::path::Path, name: &str) -> anyhow::Result<Option<TransferId>> {
    let mut f = tokio::fs::File::open(path).await?;
    let size = f.metadata().await?.len();
    let id = NEXT_CLIP_ID.fetch_add(1, Ordering::Relaxed);
    if out.send(encode_msg(&SessionMsg::FileOffer { id, name: name.to_string(), size })).await.is_err() {
        return Ok(None);
    }
    let mut buf = vec![0u8; CHUNK];
    let mut offset = 0u64;
    loop {
        let n = match f.read(&mut buf).await {
            Ok(n) => n,
            Err(e) => {
                let _ = out.send(encode_msg(&SessionMsg::FileCancel { id, reason: "erro de leitura".into() })).await;
                return Err(e.into());
            }
        };
        if n == 0 {
            break;
        }
        if offset + n as u64 > size {
            let _ = out.send(encode_msg(&SessionMsg::FileCancel { id, reason: "arquivo mudou durante o envio".into() })).await;
            anyhow::bail!("o arquivo mudou durante o envio");
        }
        let msg = SessionMsg::FileChunk { id, offset, data: buf[..n].to_vec() };
        if out.send(encode_msg(&msg)).await.is_err() {
            return Ok(None);
        }
        offset += n as u64;
    }
    if offset != size {
        let _ = out.send(encode_msg(&SessionMsg::FileCancel { id, reason: "arquivo mudou durante o envio".into() })).await;
        anyhow::bail!("o arquivo mudou durante o envio");
    }
    if out.send(encode_msg(&SessionMsg::FileDone { id })).await.is_err() {
        return Ok(None);
    }
    Ok(Some(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_skips_dirs_and_enforces_limit() {
        let d = std::env::temp_dir().join(format!("elo-clip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("pasta")).unwrap();
        std::fs::write(d.join("a.txt"), b"abc").unwrap();
        let (ok, notices) = filter_files(&[d.join("a.txt"), d.join("pasta"), d.join("nao-existe")]);
        assert_eq!(ok, vec![d.join("a.txt")]);
        assert_eq!(notices.len(), 2);
        let _ = std::fs::remove_dir_all(&d);
    }
}
