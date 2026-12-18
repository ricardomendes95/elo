# Política de privacidade do Elo

*English summary at the end.*

O Elo é um programa de acesso remoto. Ele só transmite a tela, o áudio, o teclado, o mouse, a área de transferência,
o chat e os arquivos de uma sessão **para o computador com que você escolheu se conectar**, e essa sessão é cifrada
de ponta a ponta (Noise XX). Nenhum servidor, nem os listados abaixo, consegue ver o conteúdo de uma sessão.

## Comunicações que não são com o outro computador da sessão

| Para onde | O que é enviado | Para quê | Como desativar |
|-----------|-----------------|----------|----------------|
| Diretório de ID curto (`elo-directory.ricardomendes-dev.workers.dev`, Cloudflare Workers, mantido pelo autor) | um identificador derivado do dispositivo (hash) e o endereço de rede Elo (id do nó iroh) | traduzir o ID curto de 9 dígitos no endereço do computador | Configurações → desligar "Usar o servidor de ID curto" (a conexão por endereço Elo e pela rede local continua funcionando) |
| Relays públicos do iroh (n0) | pacotes da sessão, já cifrados | reserva quando a conexão direta P2P não é possível | não há como desligar sem perder a conexão pela internet; os relays não conseguem ler o conteúdo |
| GitHub (`api.github.com` e `github.com`) | uma consulta da versão mais recente (o GitHub vê o seu IP) | avisar e instalar atualizações | Configurações → desligar "Procurar atualizações automaticamente" |

O Elo não tem telemetria, não coleta estatísticas de uso e não envia dados para anunciantes ou terceiros além dos
listados acima. Os registros (logs) ficam só no computador, na pasta de dados do Elo, e são apagados após 14 dias.

## Acesso de suporte por SSH

Quando quem está acessando pede o "acesso de suporte" e a pessoa do computador acessado aprova, o Elo liga o servidor
OpenSSH do Windows e autoriza uma chave de acesso só enquanto a sessão estiver aberta. Ao fim da sessão a chave é
removida e o serviço volta ao estado anterior. Nada disso acontece sem a aprovação na tela.

## Contato

Dúvidas: abra uma issue em https://github.com/ricardomendes95/elo/issues.

---

## English summary

Elo only sends session data (screen, audio, input, clipboard, chat, files) to the computer the user chose to connect to,
end-to-end encrypted. Outside of that, it contacts: the short-ID directory run by the author (device hash and network
address, can be disabled in Settings), public iroh relays as an encrypted fallback, and GitHub to check for updates
(can be disabled in Settings). There is no telemetry. Logs stay on the local machine.
