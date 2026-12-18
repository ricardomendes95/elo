//! Atualização automática pelas releases do GitHub.
//!
//! * A GUI consulta a última release ao abrir e a cada 6 h; havendo versão
//!   mais nova para esta arquitetura, a tela inicial mostra um cartão com
//!   "Atualizar agora".
//! * "Atualizar agora" baixa o `.exe` (SHA-256 conferido) para
//!   `%LOCALAPPDATA%\elo\update\`, abre essa cópia em modo auxiliar
//!   (`--apply-update <alvo> installed|portable`) e fecha este Elo.
//! * O auxiliar espera o Elo antigo sair e: instalado → roda a si mesmo com
//!   `--install-app` elevado (UAC), que recoloca o exe em Arquivos de Programas
//!   e o serviço; portátil → copia a si mesmo por cima do exe antigo. Depois
//!   abre o Elo atualizado.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use eframe::egui;
use elo_client_core::update::{self, Release};

/// Sufixo do asset desta arquitetura nas releases.
#[cfg(target_arch = "x86")]
pub const ASSET_SUFFIX: &str = "-x86.exe";
#[cfg(not(target_arch = "x86"))]
pub const ASSET_SUFFIX: &str = "-x64.exe";

const CHECK_EVERY: Duration = Duration::from_secs(6 * 3600);

/// Versão disponível (se houver), compartilhada com a thread de consulta.
pub type Available = Arc<Mutex<Option<Release>>>;

/// Consulta agora e depois a cada 6 h; repinta a tela quando acha algo.
/// `enabled` é lido a cada ciclo: com "Procurar atualizações automaticamente"
/// desligado, nada é enviado ao GitHub (ligar de novo vale em até 30 s).
/// `on_found` roda a cada verificação que encontra versão mais nova.
pub fn spawn_checker(
    rt: &tokio::runtime::Runtime,
    ctx: egui::Context,
    enabled: Arc<dyn Fn() -> bool + Send + Sync>,
    on_found: Arc<dyn Fn() + Send + Sync>,
) -> Available {
    let slot: Available = Arc::new(Mutex::new(None));
    let out = slot.clone();
    cleanup_old_downloads();
    rt.spawn(async move {
        let mut last: Option<std::time::Instant> = None;
        loop {
            if enabled() && last.map_or(true, |t| t.elapsed() >= CHECK_EVERY) {
                last = Some(std::time::Instant::now());
                match update::check(env!("CARGO_PKG_VERSION"), ASSET_SUFFIX).await {
                    Ok(Some(r)) => {
                        tracing::info!(versao = %r.version, "atualização disponível");
                        *out.lock().unwrap() = Some(r);
                        on_found();
                        ctx.request_repaint();
                    }
                    Ok(None) => {}
                    Err(e) => tracing::info!(error = %e, "não foi possível verificar atualizações"),
                }
            }
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
    });
    slot
}

fn update_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("elo").join("update"))
}

/// Apaga downloads de atualizações anteriores (melhor esforço; o auxiliar que
/// ainda estiver rodando fica, por estar em uso).
fn cleanup_old_downloads() {
    let Some(dir) = update_dir() else { return };
    let me = std::env::current_exe().ok();
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            if Some(e.path()) != me {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}

/// O exe "de verdade" deste Elo: quando ele roda pela cópia com Mesa
/// (`mesa.rs`), é o original de onde ela veio.
pub fn original_exe() -> std::io::Result<PathBuf> {
    match std::env::var_os("ELO_ORIGINAL_EXE") {
        Some(p) => Ok(PathBuf::from(p)),
        None => std::env::current_exe(),
    }
}

/// Baixa a release e abre o auxiliar. Em caso de sucesso, quem chama deve
/// fechar este Elo logo em seguida.
#[cfg(windows)]
pub fn download_and_launch(rt: &tokio::runtime::Handle, release: &Release) -> anyhow::Result<()> {
    let bytes = rt.block_on(update::download(release))?;
    let dir = update_dir().ok_or_else(|| anyhow::anyhow!("LOCALAPPDATA não definido"))?;
    std::fs::create_dir_all(&dir)?;
    let helper = dir.join(format!("elo-{}.exe", release.version));
    std::fs::write(&helper, &bytes)?;

    let target = original_exe()?;
    let installed = target == crate::install::installed_exe();
    tracing::info!(versao = %release.version, alvo = %target.display(), installed, "aplicando atualização");
    std::process::Command::new(&helper)
        // Herdados da cópia com Mesa: o Elo novo precisa decidir sozinho.
        .env_remove("ELO_MESA")
        .env_remove("ELO_ORIGINAL_EXE")
        .env_remove("GALLIUM_DRIVER")
        .arg("--apply-update")
        .arg(&target)
        .arg(if installed { "installed" } else { "portable" })
        .spawn()?;
    Ok(())
}

#[cfg(not(windows))]
pub fn download_and_launch(_rt: &tokio::runtime::Handle, _release: &Release) -> anyhow::Result<()> {
    anyhow::bail!("atualização automática só no Windows")
}

/// Modo auxiliar (`--apply-update <alvo> installed|portable`), rodando da
/// cópia baixada. Erros aparecem numa caixa de mensagem: não há janela.
#[cfg(windows)]
pub fn run_helper(args: &[String]) -> anyhow::Result<()> {
    let pos = args.iter().position(|a| a == "--apply-update").unwrap_or(0);
    let target = PathBuf::from(args.get(pos + 1).cloned().unwrap_or_default());
    let installed = args.get(pos + 2).is_some_and(|m| m == "installed");
    let result = apply(&target, installed);
    if let Err(e) = &result {
        tracing::error!(error = %e, "atualização falhou");
        crate::show_message_box(&format!(
            "Não foi possível atualizar o Elo.\n\n{e}\n\nBaixe a versão nova em https://github.com/{}/releases",
            update::REPO
        ));
    }
    result
}

#[cfg(windows)]
fn apply(target: &std::path::Path, installed: bool) -> anyhow::Result<()> {
    let me = std::env::current_exe()?;
    // Dá tempo ao Elo antigo de fechar (ícone da bandeja, sessões).
    std::thread::sleep(Duration::from_millis(1500));

    if installed {
        // `--install-app` elevado: fecha o que roda de Arquivos de Programas,
        // copia este exe para lá e reinstala o serviço e a tarefa de logon.
        let code = run_elevated_and_wait(&me, "--install-app")?;
        if code != 0 {
            anyhow::bail!("o instalador terminou com o código {code}");
        }
    } else {
        let mut last_err = None;
        for _ in 0..30 {
            match std::fs::copy(&me, target) {
                Ok(_) => {
                    last_err = None;
                    break;
                }
                Err(e) => {
                    last_err = Some(e);
                    std::thread::sleep(Duration::from_millis(500));
                }
            }
        }
        if let Some(e) = last_err {
            anyhow::bail!("não deu para substituir {}: {e}", target.display());
        }
    }

    std::process::Command::new(target).arg("--restarted").spawn()?;
    Ok(())
}

/// `ShellExecuteExW` com "runas" (UAC) e espera o processo terminar.
#[cfg(windows)]
fn run_elevated_and_wait(exe: &std::path::Path, args: &str) -> anyhow::Result<u32> {
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE};
    use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

    let verb = HSTRING::from("runas");
    let file = HSTRING::from(exe.as_os_str());
    let params = HSTRING::from(args);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    // SAFETY: `info` and the HSTRING buffers outlive the call; the returned
    // process handle is ours and closed below.
    unsafe {
        ShellExecuteExW(&mut info).map_err(|e| anyhow::anyhow!("o Windows não confirmou a elevação (UAC cancelado?): {e}"))?;
        // Cópia do campo: no x86 a struct é empacotada (sem alinhamento).
        let process = info.hProcess;
        if process.is_invalid() {
            return Ok(0);
        }
        WaitForSingleObject(process, INFINITE);
        let mut code = 0u32;
        let _ = GetExitCodeProcess(process, &mut code);
        let _ = CloseHandle(process);
        Ok(code)
    }
}
