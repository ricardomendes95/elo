# Mesa (OpenGL por software)

`opengl32.dll` + `libgallium_wgl.dll` do Mesa 26.3.1 (llvmpipe), do pacote
`mesa3d-26.3.1-release-msvc.7z` de https://github.com/pal1000/mesa-dist-win
(licença MIT), compactados com `zstd -19`. Só a arquitetura do alvo entra no
`.exe` (ver `crates/gui/src/mesa.rs`). Usados apenas quando o OpenGL do sistema
não serve (< 2.0).
