# Assinatura de código (SignPath Foundation)

O objetivo é distribuir o `elo.exe` assinado, para o Windows Defender e o SmartScreen pararem de tratá-lo como
desconhecido. O certificado é gratuito pela SignPath Foundation (projetos de código aberto). Regras completas:
https://signpath.org/terms.

## O que já está pronto no repositório

- Licença MIT (`LICENSE`, `Cargo.toml`), exigida pela fundação (licença aprovada pela OSI).
- `PRIVACY.md` e a seção **Code signing policy** do `README.md`, com o texto obrigatório, os papéis e a privacidade.
- `.github/workflows/release.yml`: numa tag `vX.Y.Z`, compila x64 e x86 num runner do GitHub, roda os testes, envia
  os dois `.exe` ao SignPath, espera a aprovação manual e publica os assinados no release (nomes que o atualizador do
  Elo espera: `elo-X.Y.Z-x64.exe` e `elo-X.Y.Z-x86.exe`). O APK do Android continua sendo anexado à parte.
- `.signpath/artifact-configuration.xml`: cópia da configuração de artefato para cadastrar no SignPath.

## O que só o dono do projeto pode fazer

1. **MFA** ligado na conta do GitHub (obrigatório para todos os membros) e, depois, na conta do SignPath.
2. **Publicar** estes arquivos (commit e push na `main`); a fundação avalia o repositório público.
3. **Pedir o certificado** em https://signpath.org/apply, informando o repositório
   `https://github.com/ricardomendes95/elo`, que é um app de acesso remoto para Windows, e o link da política
   (seção "Code signing policy" do README).
4. Quando aprovado, no painel do SignPath:
   - instalar o app do SignPath no GitHub e vincular o *Trusted Build System* "GitHub.com" ao projeto;
   - criar o projeto com slug `elo`, a política de assinatura `release-signing` (com aprovação manual) e a
     configuração de artefato `elo-exes` com o conteúdo de `.signpath/artifact-configuration.xml`, com restrição
     de metadados (product name `Elo` e product version igual à versão do release);
   - gerar um API token de um usuário CI com permissão de submitter.
5. No GitHub (Settings → Secrets and variables → Actions): segredo `SIGNPATH_API_TOKEN` e variável
   `SIGNPATH_ORGANIZATION_ID`.

## Pendências no código para cumprir os termos

Os interruptores de **servidor de ID curto** e **procura de atualizações** e o aviso de privacidade na primeira execução
foram implementados na 0.3.11 (Configurações → Conexão → Privacidade).

- O acesso de suporte por SSH e a exceção do Defender só acontecem com aviso e aprovação na tela (os termos proíbem
  alterar a configuração do sistema sem aviso).

## Como lançar uma versão assinada

1. Atualize `version` em `Cargo.toml` (workspace) e faça commit.
2. `git tag vX.Y.Z && git push origin vX.Y.Z`.
3. Aprove o pedido de assinatura no SignPath quando ele aparecer.
4. Anexe o APK: `gh release upload vX.Y.Z elo-android-X.Y.Z.apk`.
