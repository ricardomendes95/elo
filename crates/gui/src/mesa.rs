//! OpenGL por software (Mesa llvmpipe) para máquinas cujo OpenGL não chega a
//! 2.0 — VM sem driver 3D, "Adaptador de Vídeo Básico da Microsoft", GPU antiga.
//!
//! O `opengl32.dll` é importado pelo `elo.exe` na carga do processo, então o
//! Windows só usa o do Mesa se ele estiver na pasta do `.exe` *antes* de abrir.
//! Por isso, quando o OpenGL do sistema falha, montamos uma cópia do Elo com o
//! Mesa ao lado em `%LOCALAPPDATA%\elo\gl-<versão>-<arq>\` e a abrimos. Nada é
//! gravado ao lado do `.exe` original (evita que outros programas da mesma
//! pasta, como a Área de Trabalho, passem a carregar o Mesa) e nada disso roda
//! em máquinas onde o OpenGL funciona.

use std::path::PathBuf;
use std::{env, fs, io};

/// Marca o processo aberto por [`relaunch`], para não entrar em laço se nem o
/// Mesa funcionar.
const ENV_MARK: &str = "ELO_MESA";
const MESA_VERSION: &str = "26.3.1";

#[cfg(target_arch = "x86_64")]
const ARCH: &str = "x64";
#[cfg(target_arch = "x86_64")]
const FILES: &[(&str, &[u8])] = &[
    ("libgallium_wgl.dll", include_bytes!("../assets/mesa/x64-libgallium_wgl.dll.zst")),
    ("opengl32.dll", include_bytes!("../assets/mesa/x64-opengl32.dll.zst")),
];

#[cfg(target_arch = "x86")]
const ARCH: &str = "x86";
#[cfg(target_arch = "x86")]
const FILES: &[(&str, &[u8])] = &[
    ("libgallium_wgl.dll", include_bytes!("../assets/mesa/x86-libgallium_wgl.dll.zst")),
    ("opengl32.dll", include_bytes!("../assets/mesa/x86-opengl32.dll.zst")),
];

/// Este processo já é a cópia com o Mesa (não tentar de novo).
pub fn already_tried() -> bool {
    env::var_os(ENV_MARK).is_some()
}

/// Monta a cópia com o Mesa e a abre com os mesmos argumentos. Quem chama deve
/// sair logo depois: a cópia espera o mutex de instância única (`--restarted`).
pub fn relaunch() -> anyhow::Result<()> {
    let base = env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("LOCALAPPDATA não definido"))?;
    let dir = base.join("elo").join(format!("gl-{MESA_VERSION}-{ARCH}"));
    fs::create_dir_all(&dir)?;

    for (name, zst) in FILES {
        let dest = dir.join(name);
        if dest.exists() {
            continue;
        }
        let tmp = dir.join(format!("{name}.tmp"));
        let mut dec = ruzstd::decoding::StreamingDecoder::new(*zst)
            .map_err(|e| anyhow::anyhow!("Mesa {name}: {e}"))?;
        let mut out = fs::File::create(&tmp)?;
        io::copy(&mut dec, &mut out)?;
        drop(out);
        fs::rename(&tmp, &dest)?;
    }

    let me = env::current_exe()?;
    let exe = dir.join("elo.exe");
    if me != exe && !same_file_contents(&me, &exe) {
        // Falha se a cópia antiga estiver aberta; aí usamos a que existe.
        if let Err(e) = fs::copy(&me, &exe) {
            if !exe.exists() {
                return Err(e.into());
            }
            tracing::warn!("Não deu para atualizar {} ({e}); usando a cópia existente", exe.display());
        }
    }

    let mut args: Vec<_> = env::args_os().skip(1).collect();
    if !args.iter().any(|a| a == "--restarted") {
        args.push("--restarted".into());
    }
    tracing::info!("Abrindo o Elo com OpenGL por software (Mesa): {}", exe.display());
    std::process::Command::new(&exe)
        .args(args)
        .current_dir(&dir)
        .env(ENV_MARK, "1")
        // O atualizador (`update.rs`) substitui o original, não esta cópia.
        .env("ELO_ORIGINAL_EXE", env::var_os("ELO_ORIGINAL_EXE").unwrap_or_else(|| me.clone().into_os_string()))
        .env("GALLIUM_DRIVER", "llvmpipe")
        .spawn()?;
    Ok(())
}

fn same_file_contents(a: &std::path::Path, b: &std::path::Path) -> bool {
    match (fs::metadata(a), fs::metadata(b)) {
        (Ok(ma), Ok(mb)) if ma.len() == mb.len() => {
            matches!((fs::read(a), fs::read(b)), (Ok(x), Ok(y)) if x == y)
        }
        _ => false,
    }
}
