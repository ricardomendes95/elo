//! Novidades do Elo: o `CHANGELOG.md` da raiz é embutido no executável e a
//! seção da versão em execução aparece na primeira abertura após atualizar.

/// Texto completo do changelog (seções `## X.Y.Z`, a mais nova primeiro).
const CHANGELOG: &str = include_str!("../../../CHANGELOG.md");

/// Linhas entre `## <versão>` e o próximo `## ` (sem os títulos).
pub fn section(text: &str, version: &str) -> Option<String> {
    let mut lines = text.lines();
    let heading = lines.by_ref().find(|l| l.trim().strip_prefix("## ").is_some_and(|v| v.trim() == version))?;
    let _ = heading;
    let body: Vec<&str> = lines.take_while(|l| !l.starts_with("## ")).collect();
    let body = body.join("\n").trim().to_string();
    (!body.is_empty()).then_some(body)
}

/// Markdown simples → texto: tira `**`/`` ` ``, troca `- ` por `• ` e junta
/// linhas de continuação (indentadas) ao item anterior.
pub fn plain(md: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    for raw in md.lines() {
        let line = raw.replace("**", "").replace('`', "");
        let t = line.trim();
        if t.is_empty() {
            if out.last().is_some_and(|l| !l.is_empty()) {
                out.push(String::new());
            }
        } else if let Some(item) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) {
            out.push(format!("• {item}"));
        } else if line.starts_with(' ') && out.last().is_some_and(|l| !l.is_empty()) {
            let last = out.last_mut().unwrap();
            last.push(' ');
            last.push_str(t);
        } else {
            out.push(t.to_string());
        }
    }
    while out.last().is_some_and(|l| l.is_empty()) {
        out.pop();
    }
    out.join("\n")
}

/// Novidades (texto simples) da versão em execução, se houver seção para ela.
pub fn current_notes() -> Option<String> {
    section(CHANGELOG, env!("CARGO_PKG_VERSION")).map(|s| plain(&s))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "# Novidades\n\n<!-- x -->\n\n## 0.2.0\n\n- **Novo:** coisa\n  continua aqui\n- outra\n\n## 0.1.0\n\n- velha\n";

    #[test]
    fn extracts_only_the_requested_section() {
        let s = section(SAMPLE, "0.2.0").unwrap();
        assert!(s.contains("coisa") && s.contains("outra") && !s.contains("velha"));
        assert_eq!(section(SAMPLE, "0.1.0").unwrap(), "- velha");
        assert!(section(SAMPLE, "9.9.9").is_none());
    }

    #[test]
    fn plain_text_strips_markup_and_joins_continuations() {
        let p = plain(&section(SAMPLE, "0.2.0").unwrap());
        assert_eq!(p, "• Novo: coisa continua aqui\n• outra");
    }

    #[test]
    fn embedded_changelog_has_current_version() {
        assert!(current_notes().is_some(), "CHANGELOG.md sem a seção da versão atual");
    }
}
