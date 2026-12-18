//! File-transfer bookkeeping used by both session loops. The wire messages
//! live in `elo_protocol` (`FileOffer`/`FileAccept`/`FileChunk`/`FileDone`).
//! This module tracks an in-progress *incoming* transfer: it validates offsets
//! and sizes so a peer cannot write outside the declared length.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{bail, Result};
use elo_protocol::TransferId;

/// Preferred chunk payload size for outgoing files (bytes).
pub const CHUNK: usize = 60 * 1024;

/// Máximo de transferências recebidas simultaneamente numa sessão.
pub const MAX_INCOMING: usize = 32;

/// An incoming file being reassembled in memory.
pub struct IncomingFile {
    pub id: TransferId,
    pub name: String,
    pub size: u64,
    buf: Vec<u8>,
}

impl IncomingFile {
    pub fn new(id: TransferId, name: String, size: u64) -> Self {
        Self { id, name, size, buf: Vec::with_capacity(size.min(16 * 1024 * 1024) as usize) }
    }

    /// Accept a chunk. Enforces contiguous, in-bounds writes.
    pub fn push(&mut self, offset: u64, data: &[u8]) -> Result<()> {
        if offset != self.buf.len() as u64 {
            bail!("non-contiguous chunk: got offset {offset}, expected {}", self.buf.len());
        }
        if offset + data.len() as u64 > self.size {
            bail!("chunk overruns declared size {}", self.size);
        }
        self.buf.extend_from_slice(data);
        Ok(())
    }

    pub fn is_complete(&self) -> bool {
        self.buf.len() as u64 == self.size
    }

    /// Consume the finished file's bytes.
    pub fn finish(self) -> Result<Vec<u8>> {
        if !self.is_complete() {
            bail!("file {} incomplete: {}/{} bytes", self.name, self.buf.len(), self.size);
        }
        Ok(self.buf)
    }
}

/// Tira qualquer componente de caminho de um nome vindo do peer.
pub fn sanitize_name(name: &str) -> String {
    Path::new(name)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty() && s != "." && s != "..")
        .unwrap_or_else(|| "download.bin".to_string())
}

/// `numbered_name("a.txt", 0)` = `a.txt`; `numbered_name("a.txt", 2)` = `a (2).txt`.
pub fn numbered_name(name: &str, n: u32) -> String {
    if n == 0 {
        return name.to_string();
    }
    match name.rfind('.') {
        Some(dot) if dot > 0 => format!("{} ({n}){}", &name[..dot], &name[dot..]),
        _ => format!("{name} ({n})"),
    }
}

/// Grava `data` em `dir/name`; se já existir, usa `nome (1).ext`, `nome (2).ext`…
/// (criação exclusiva: nunca sobrescreve). Devolve o caminho gravado.
pub async fn write_unique(dir: &Path, name: &str, data: &[u8]) -> std::io::Result<PathBuf> {
    use tokio::io::AsyncWriteExt;
    for n in 0..10_000u32 {
        let path = dir.join(numbered_name(name, n));
        match tokio::fs::OpenOptions::new().write(true).create_new(true).open(&path).await {
            Ok(mut f) => {
                f.write_all(data).await?;
                f.flush().await?;
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "nomes esgotados"))
}

/// Arquivo recebido e concluído nesta sessão.
#[derive(Debug, Clone)]
pub struct DoneFile {
    pub path: PathBuf,
    /// Nome original (sem o " (1)" do destino).
    pub name: String,
}

/// Transferências recebidas de uma sessão: várias em paralelo, por id.
#[derive(Default)]
pub struct IncomingSet {
    files: HashMap<TransferId, IncomingFile>,
    done: HashMap<TransferId, DoneFile>,
}

impl IncomingSet {
    pub fn new() -> Self {
        Self::default()
    }

    /// `FileOffer`. Erro se houver transferências demais em andamento.
    pub fn offer(&mut self, id: TransferId, name: &str, size: u64) -> Result<()> {
        if !self.files.contains_key(&id) && self.files.len() >= MAX_INCOMING {
            bail!("transferências simultâneas demais (máx. {MAX_INCOMING})");
        }
        self.files.insert(id, IncomingFile::new(id, sanitize_name(name), size));
        Ok(())
    }

    /// `FileChunk`. Em chunk inválido descarta a transferência e devolve o erro.
    pub fn chunk(&mut self, id: TransferId, offset: u64, data: &[u8]) -> Result<()> {
        if let Some(f) = self.files.get_mut(&id) {
            if let Err(e) = f.push(offset, data) {
                self.files.remove(&id);
                return Err(e);
            }
        }
        Ok(())
    }

    /// `FileCancel`.
    pub fn cancel(&mut self, id: TransferId) {
        self.files.remove(&id);
    }

    /// `FileDone`: grava em `dir` sem sobrescrever e registra o arquivo como concluído.
    /// `None` se o id não existe.
    pub async fn finish(&mut self, id: TransferId, dir: &Path) -> Option<Result<PathBuf>> {
        let f = self.files.remove(&id)?;
        let name = f.name.clone();
        let data = match f.finish() {
            Ok(d) => d,
            Err(e) => return Some(Err(e)),
        };
        match write_unique(dir, &name, &data).await {
            Ok(path) => {
                self.done.insert(id, DoneFile { path: path.clone(), name });
                Some(Ok(path))
            }
            Err(e) => Some(Err(e.into())),
        }
    }

    /// Tira do registro os arquivos concluídos com estes ids (para `ClipboardFiles`).
    pub fn take_done(&mut self, ids: &[TransferId]) -> Vec<DoneFile> {
        ids.iter().filter_map(|id| self.done.remove(id)).collect()
    }
}

/// Um nome de subpasta criado por [`stage_clip_files`] (só dígitos e '-').
fn is_clip_subdir(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_digit() || c == '-')
}

/// Início de sessão: apaga o que sobrou das colagens antigas em `clip_dir` (só as
/// subpastas que nós criamos) e garante que a pasta existe.
pub async fn reset_clip_dir(clip_dir: &Path) {
    if let Ok(mut rd) = tokio::fs::read_dir(clip_dir).await {
        while let Ok(Some(e)) = rd.next_entry().await {
            if is_clip_subdir(&e.file_name().to_string_lossy()) {
                let _ = tokio::fs::remove_dir_all(e.path()).await;
            }
        }
    }
    let _ = tokio::fs::create_dir_all(clip_dir).await;
}

/// `ClipboardFiles`: move os arquivos já recebidos para `clip_dir/<timestamp>/<nome original>`
/// e devolve os novos caminhos (a lista a colocar na área de transferência).
pub async fn stage_clip_files(set: &mut IncomingSet, ids: &[TransferId], clip_dir: &Path) -> Vec<PathBuf> {
    let files = set.take_done(&ids[..ids.len().min(1000)]);
    if files.is_empty() {
        return Vec::new();
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let mut sub = clip_dir.join(stamp.to_string());
    let mut n = 0u32;
    while tokio::fs::create_dir(&sub).await.is_err() {
        n += 1;
        if n > 1000 || tokio::fs::create_dir_all(clip_dir).await.is_err() {
            return Vec::new();
        }
        sub = clip_dir.join(format!("{stamp}-{n}"));
    }
    let mut out = Vec::new();
    for f in files {
        let dest = sub.join(sanitize_name(&f.name));
        if tokio::fs::rename(&f.path, &dest).await.is_ok() {
            out.push(dest);
        } else if tokio::fs::copy(&f.path, &dest).await.is_ok() {
            let _ = tokio::fs::remove_file(&f.path).await;
            out.push(dest);
        }
    }
    out
}

/// Split a buffer into `(offset, slice)` chunks of at most [`CHUNK`] bytes.
pub fn chunks(data: &[u8]) -> impl Iterator<Item = (u64, &[u8])> {
    data.chunks(CHUNK)
        .enumerate()
        .map(|(i, c)| ((i * CHUNK) as u64, c))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reassembles_in_order() {
        let mut f = IncomingFile::new(1, "x".into(), 5);
        f.push(0, &[1, 2, 3]).unwrap();
        f.push(3, &[4, 5]).unwrap();
        assert!(f.is_complete());
        assert_eq!(f.finish().unwrap(), vec![1, 2, 3, 4, 5]);
    }

    #[test]
    fn rejects_gap_and_overrun() {
        let mut f = IncomingFile::new(1, "x".into(), 3);
        assert!(f.push(1, &[1]).is_err()); // gap
        assert!(f.push(0, &[1, 2, 3, 4]).is_err()); // overrun
    }

    #[test]
    fn numbered_names() {
        assert_eq!(numbered_name("a.txt", 0), "a.txt");
        assert_eq!(numbered_name("a.txt", 1), "a (1).txt");
        assert_eq!(numbered_name("a.tar.gz", 2), "a.tar (2).gz");
        assert_eq!(numbered_name("semext", 3), "semext (3)");
        assert_eq!(numbered_name(".bashrc", 1), ".bashrc (1)");
    }

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("elo-tr-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[tokio::test]
    async fn write_unique_never_overwrites() {
        let d = tmpdir("uniq");
        let a = write_unique(&d, "x.txt", b"1").await.unwrap();
        let b = write_unique(&d, "x.txt", b"2").await.unwrap();
        let c = write_unique(&d, "x.txt", b"3").await.unwrap();
        assert_eq!(a.file_name().unwrap(), "x.txt");
        assert_eq!(b.file_name().unwrap(), "x (1).txt");
        assert_eq!(c.file_name().unwrap(), "x (2).txt");
        assert_eq!(std::fs::read(&a).unwrap(), b"1");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn interleaved_transfers_both_arrive() {
        let d = tmpdir("inter");
        let mut set = IncomingSet::new();
        set.offer(1, "a.bin", 4).unwrap();
        set.offer(2, "../b.bin", 4).unwrap();
        set.chunk(1, 0, &[1, 1]).unwrap();
        set.chunk(2, 0, &[2, 2]).unwrap();
        set.chunk(1, 2, &[1, 1]).unwrap();
        set.chunk(2, 2, &[2, 2]).unwrap();
        let pa = set.finish(1, &d).await.unwrap().unwrap();
        let pb = set.finish(2, &d).await.unwrap().unwrap();
        assert_eq!(std::fs::read(pa).unwrap(), [1, 1, 1, 1]);
        assert_eq!(pb.file_name().unwrap(), "b.bin");
        assert_eq!(std::fs::read(pb).unwrap(), [2, 2, 2, 2]);
        assert!(set.finish(1, &d).await.is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn limit_and_cancel() {
        let mut set = IncomingSet::new();
        for i in 0..MAX_INCOMING as u32 {
            set.offer(i, "f", 1).unwrap();
        }
        assert!(set.offer(999, "f", 1).is_err());
        set.cancel(0);
        assert!(set.offer(999, "f", 1).is_ok());
    }

    #[tokio::test]
    async fn stage_moves_to_clip_dir_with_original_name() {
        let d = tmpdir("stage");
        let clip = d.join(".elo-colar");
        reset_clip_dir(&clip).await;
        let mut set = IncomingSet::new();
        std::fs::write(d.join("r.txt"), b"old").unwrap();
        set.offer(5, "r.txt", 2).unwrap();
        set.chunk(5, 0, &[7, 8]).unwrap();
        let saved = set.finish(5, &d).await.unwrap().unwrap();
        assert_eq!(saved.file_name().unwrap(), "r (1).txt");
        let staged = stage_clip_files(&mut set, &[5, 77], &clip).await;
        assert_eq!(staged.len(), 1);
        assert_eq!(staged[0].file_name().unwrap(), "r.txt");
        assert_eq!(std::fs::read(&staged[0]).unwrap(), [7, 8]);
        assert!(!saved.exists());
        assert_eq!(std::fs::read(d.join("r.txt")).unwrap(), b"old");
        reset_clip_dir(&clip).await;
        assert!(!staged[0].exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn chunking_covers_everything() {
        let data: Vec<u8> = (0..(CHUNK as u32 * 2 + 7)).map(|i| i as u8).collect();
        let mut seen = 0u64;
        let mut reassembled = Vec::new();
        for (off, c) in chunks(&data) {
            assert_eq!(off, seen);
            seen += c.len() as u64;
            reassembled.extend_from_slice(c);
        }
        assert_eq!(reassembled, data);
    }
}
