//! Ditado pelo `/voice` do Claude Code. O CLI só o oferece na tela interativa, então o Lume abre essa
//! tela num terminal escondido e aperta a tecla do ditado por você. O texto final chega por um hook
//! `UserPromptSubmit`, que barra o envio antes de ele ir a um modelo; o provisório é lido da tela.

use super::INHERITED_ENV;
use crate::application::{AppError, AppResult};
use crate::domain::account::{Account, Provider};
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use serde::Serialize;
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

const TICK: Duration = Duration::from_millis(60);
const READY_TIMEOUT: Duration = Duration::from_secs(25);
const LISTEN_TIMEOUT: Duration = Duration::from_secs(8);
const FINISH_TIMEOUT: Duration = Duration::from_secs(15);
/// Sem gravar nem transcrever por este tempo, o CLI só pôs o texto no campo (frase curta), sem enviar.
const SETTLED: Duration = Duration::from_millis(1200);
/// Intervalo entre teclas nas telas iniciais, para a tela seguinte aparecer.
const KEY_PAUSE: Duration = Duration::from_millis(700);
/// Tela larga: quase nenhuma frase quebra de linha.
const SIZE: PtySize = PtySize { rows: 60, cols: 400, pixel_width: 0, pixel_height: 0 };
/// Começo do campo de mensagem; o segundo é o dos terminais do Windows sem esses símbolos.
const MARKS: [char; 2] = ['❯', '>'];
const CURSOR_QUERY: &[u8] = b"\x1b[6n";
/// Variável que diz ao hook onde deixar o texto.
const FILE_VAR: &str = "LUME_VOICE_FILE";
/// Guarda o texto e barra o envio (saída 2), mesmo que a gravação falhe.
#[cfg(unix)]
const HOOK: &str = r#"cat > "$LUME_VOICE_FILE.tmp"; mv "$LUME_VOICE_FILE.tmp" "$LUME_VOICE_FILE"; exit 2"#;

#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DictationEvent {
    Listening,
    /// Tudo o que foi dito até aqui; enquanto não é `done`, o próximo o substitui.
    Text { text: String, done: bool },
    Error { message: String },
    Ended,
}

/// Avisos do CLI enquanto o microfone está aberto.
const RECORDING: &[&str] = &["tap to send", "listening"];

const RUN: u8 = 0;
const STOP: u8 = 1;
const CANCEL: u8 = 2;

/// Pedido feito ao ditado em andamento (`RUN`, `STOP` ou `CANCEL`).
static CURRENT: Mutex<Option<Arc<AtomicU8>>> = Mutex::new(None);

#[cfg(unix)]
fn hook() -> AppResult<serde_json::Value> {
    Ok(serde_json::json!({ "type": "command", "command": HOOK }))
}

/// No Windows o shell dos hooks varia (Git Bash ou PowerShell), então o hook é o próprio Lume: com `args`,
/// o CLI o executa direto, e `run_as_hook` faz o trabalho.
#[cfg(windows)]
fn hook() -> AppResult<serde_json::Value> {
    let exe = std::env::current_exe().map_err(failed)?;
    // Nos testes, o executável em uso é o de testes; o Lume fica em uma das pastas acima.
    #[cfg(test)]
    let exe = exe.ancestors().map(|dir| dir.join("Lume.exe")).find(|exe| exe.is_file()).expect("Lume.exe compilado");
    Ok(serde_json::json!({ "type": "command", "command": exe, "args": [] }))
}

/// Se este processo é o hook do ditado, guarda o texto, barra o envio (saída 2) e encerra.
#[cfg(windows)]
pub fn run_as_hook() {
    let Some(file) = std::env::var_os(FILE_VAR).map(PathBuf::from) else { return };
    let mut prompt = vec![];
    let _ = std::io::stdin().read_to_end(&mut prompt);
    let partial = file.with_extension("tmp");
    let _ = std::fs::write(&partial, prompt).and_then(|_| std::fs::rename(&partial, &file));
    std::process::exit(2);
}

/// Conta que faz o ditado: a do computador, que já usa a tela interativa, ou a primeira do Claude.
/// O ditado não conta no limite de uso, então uma conta no limite também serve.
pub fn account(accounts: &[Account]) -> Option<&Account> {
    accounts
        .iter()
        .filter(|a| a.provider == Provider::Claude && a.enabled && a.auth_ok)
        .min_by_key(|a| (a.config_dir.is_some(), a.priority))
}

/// Começa um ditado; o que estava em andamento é descartado.
pub fn start(cli: PathBuf, config_dir: Option<String>, cwd: String, emit: impl Fn(DictationEvent) + Send + 'static) {
    let request = Arc::new(AtomicU8::new(RUN));
    if let Some(previous) = CURRENT.lock().unwrap().replace(request.clone()) {
        previous.store(CANCEL, Ordering::Relaxed);
    }
    std::thread::spawn(move || {
        let end = match dictate(&cli, config_dir.as_deref(), &cwd, &request, &emit) {
            Ok(()) => DictationEvent::Ended,
            Err(AppError(message)) => DictationEvent::Error { message },
        };
        if request.load(Ordering::Relaxed) != CANCEL {
            emit(end);
        }
    });
}

/// Fecha o microfone; com `cancel`, o que foi dito é descartado.
pub fn stop(cancel: bool) {
    if let Some(request) = CURRENT.lock().unwrap().as_ref() {
        request.fetch_max(if cancel { CANCEL } else { STOP }, Ordering::Relaxed);
    }
}

/// A tela do Claude Code num terminal escondido. Ao sair de cena, o processo morre e o microfone fecha.
struct Tui {
    child: Box<dyn Child + Send + Sync>,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    /// O terminal existe enquanto isto existir; no Windows, a leitura da saída só termina depois.
    _master: Box<dyn MasterPty + Send>,
    screen: Arc<Mutex<vt100::Parser>>,
    /// Onde o hook deixa o texto final.
    file: PathBuf,
}

impl Drop for Tui {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.file);
    }
}

fn failed(e: impl std::fmt::Display) -> AppError {
    AppError(format!("Não foi possível abrir o ditado do Claude Code: {e}"))
}

impl Tui {
    fn open(cli: &Path, config_dir: Option<&str>, cwd: &str) -> AppResult<Tui> {
        let file = std::env::temp_dir().join(format!("lume-voice-{}.json", uuid::Uuid::new_v4()));
        let settings = serde_json::json!({
            "voice": { "enabled": true, "mode": "tap" },
            "language": "pt",
            "hooks": { "UserPromptSubmit": [{ "hooks": [hook()?] }] },
        });
        let mut cmd = CommandBuilder::new(cli);
        // Sem as configurações, os conectores e as ferramentas do usuário: abre mais rápido e só dita.
        cmd.args(["--settings", &settings.to_string(), "--setting-sources", "", "--strict-mcp-config", "--tools", ""]);
        cmd.cwd(cwd);
        // Uma chave de API teria precedência sobre o login, e o /voice só funciona com o login.
        for key in INHERITED_ENV.iter().chain(&["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "TERM_PROGRAM"]) {
            cmd.env_remove(key);
        }
        if let Some(dir) = config_dir {
            cmd.env("CLAUDE_CONFIG_DIR", dir);
        }
        if let Some(path) = super::shell_path() {
            cmd.env("PATH", path);
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("LANG", "pt_BR.UTF-8");
        cmd.env(FILE_VAR, &file);
        // O que é ditado não vira conversa no histórico.
        cmd.env("CLAUDE_CODE_SKIP_PROMPT_HISTORY", "1");
        cmd.env("CLAUDE_CODE_AUTO_CONNECT_IDE", "false");
        cmd.env("DISABLE_AUTOUPDATER", "1");

        let pair = native_pty_system().openpty(SIZE).map_err(failed)?;
        let mut reader = pair.master.try_clone_reader().map_err(failed)?;
        let writer = Arc::new(Mutex::new(pair.master.take_writer().map_err(failed)?));
        let child = pair.slave.spawn_command(cmd).map_err(failed)?;
        let screen = Arc::new(Mutex::new(new_screen()));
        let sink = screen.clone();
        let answers = writer.clone();
        std::thread::spawn(move || {
            let mut buffer = [0u8; 8192];
            while let Ok(n @ 1..) = reader.read(&mut buffer) {
                // O terminal do Windows pergunta onde está o cursor e só segue depois da resposta.
                if buffer[..n].windows(CURSOR_QUERY.len()).any(|bytes| bytes == CURSOR_QUERY) {
                    let mut writer = answers.lock().unwrap();
                    let _ = writer.write_all(b"\x1b[1;1R").and_then(|_| writer.flush());
                }
                sink.lock().unwrap().process(&buffer[..n]);
            }
        });
        Ok(Tui { child, writer, _master: pair.master, screen, file })
    }

    fn rows(&self) -> Vec<String> {
        rows(&self.screen.lock().unwrap())
    }

    fn press(&mut self, keys: &str) -> AppResult<()> {
        let mut writer = self.writer.lock().unwrap();
        writer.write_all(keys.as_bytes()).and_then(|_| writer.flush()).map_err(failed)
    }

    /// Texto barrado pelo hook, quando o CLI já o enviou.
    fn submitted(&self) -> Option<String> {
        let json: serde_json::Value = serde_json::from_slice(&std::fs::read(&self.file).ok()?).ok()?;
        Some(json["prompt"].as_str()?.trim().to_owned())
    }

    /// Passa das telas iniciais e espera o campo de mensagem; `false` se `stopped` antes disso.
    fn ready(&mut self, stopped: impl Fn() -> bool) -> AppResult<bool> {
        let started = Instant::now();
        let mut last_key: Option<Instant> = None;
        while composer(&self.rows()).is_none() {
            if stopped() {
                return Ok(false);
            }
            self.alive()?;
            if started.elapsed() > READY_TIMEOUT {
                return Err(AppError("O Claude Code demorou demais para abrir o ditado.".into()));
            }
            if last_key.is_none_or(|at| at.elapsed() > KEY_PAUSE)
                && let Some(key) = intro_key(&self.rows())?
            {
                self.press(key)?;
                last_key = Some(Instant::now());
            }
            std::thread::sleep(TICK);
        }
        Ok(!stopped())
    }

    fn alive(&mut self) -> AppResult<()> {
        match self.child.try_wait() {
            Ok(None) => Ok(()),
            _ => Err(AppError("O Claude Code encerrou antes de terminar o ditado.".into())),
        }
    }
}

fn new_screen() -> vt100::Parser {
    let size = |n: u16| std::num::NonZeroU16::new(n).expect("tamanho fixo, maior que zero");
    vt100::Parser::new(size(SIZE.rows), size(SIZE.cols), 0)
}

fn rows(parser: &vt100::Parser) -> Vec<String> {
    parser.screen().contents().lines().map(|l| l.trim_end().to_owned()).collect()
}

/// Linhas do campo de mensagem do CLI: fica entre duas linhas horizontais. `None` se ele não está na tela.
fn field(rows: &[String]) -> Option<std::ops::Range<usize>> {
    let line = |row: &String| row.starts_with("──");
    let start = rows.iter().enumerate().rposition(|(i, row)| row.starts_with(MARKS) && i > 0 && line(&rows[i - 1]))?;
    let end = start + rows[start..].iter().position(line)?;
    Some(start..end)
}

/// Texto do campo de mensagem do CLI.
fn composer(rows: &[String]) -> Option<String> {
    let text = rows[field(rows)?].iter().map(|r| r.strip_prefix(MARKS).unwrap_or(r).trim()).collect::<Vec<_>>().join(" ");
    // Sem texto, o campo mostra um exemplo; ao ouvir, o cursor vira uma barrinha de volume.
    let text = text.trim_matches(|c: char| c.is_whitespace() || ('▁'..='█').contains(&c));
    Some(if text.starts_with("Try \"") { String::new() } else { text.to_owned() })
}

/// A tela sem o campo: o que foi dito ("listening", "RECIFE") não pode passar por aviso do CLI.
fn status(mut rows: Vec<String>) -> Vec<String> {
    if let Some(field) = field(&rows) {
        rows.drain(field);
    }
    rows
}

/// Aviso de que o ditado foi interrompido por uma falha.
fn failure(status: &[String]) -> Option<AppError> {
    const FAILURES: [&str; 4] = ["No audio detected", "lost the microphone", "lost the connection", "Voice stream error"];
    // Outros avisos dividem a linha com este, separados por espaços.
    let notice = status.iter().flat_map(|row| row.split("  ")).find(|part| FAILURES.iter().any(|text| part.contains(text)))?;
    Some(AppError(format!("O /voice do Claude Code interrompeu o ditado: {}", notice.trim())))
}

fn shows(rows: &[String], texts: &[&str]) -> bool {
    rows.iter().any(|row| texts.iter().any(|text| row.contains(text)))
}

/// Tecla para passar das telas iniciais, numa conta que nunca abriu a tela interativa.
fn intro_key(rows: &[String]) -> AppResult<Option<&'static str>> {
    if shows(rows, &["Select login method"]) {
        return Err(AppError("O ditado usa o login do Claude: entre de novo na conta, na tela Contas.".into()));
    }
    // A pasta é a do próprio Lume. A pergunta vem com "No, exit" escolhido.
    if shows(rows, &["trust this folder", "Trust this folder"]) {
        return Ok(if shows(rows, &["❯ Yes", "❯ 1. Yes", "> Yes", "> 1. Yes"]) { Some("\r") } else { Some("\x1b[B") });
    }
    Ok(shows(rows, &["Choose the text style", "Press Enter to continue"]).then_some("\r"))
}

fn dictate(cli: &Path, config_dir: Option<&str>, cwd: &str, request: &AtomicU8, emit: &impl Fn(DictationEvent)) -> AppResult<()> {
    let requested = || request.load(Ordering::Relaxed);
    let mut tui = Tui::open(cli, config_dir, cwd)?;

    // Parado antes de o microfone abrir: não há o que transcrever.
    if !tui.ready(|| requested() != RUN)? {
        return Ok(());
    }
    tui.press(" ")?;
    let pressed = Instant::now();
    while !shows(&status(tui.rows()), RECORDING) {
        if requested() == CANCEL {
            return Ok(());
        }
        tui.alive()?;
        if pressed.elapsed() > LISTEN_TIMEOUT {
            return Err(AppError(match reason(&tui.rows()) {
                _ if custom_key(config_dir) => "A tecla do /voice foi trocada no keybindings.json do Claude Code; o ditado do Lume só funciona com a barra de espaço.".into(),
                Some(reason) => format!("O /voice do Claude Code não abriu o microfone: {reason}"),
                None => "O /voice do Claude Code não abriu o microfone.".into(),
            }));
        }
        std::thread::sleep(TICK);
    }
    emit(DictationEvent::Listening);

    let mut heard = String::new();
    let mut stopping: Option<Instant> = None;
    let mut busy = Instant::now();
    let mut sent = false;
    let mut failed = None;
    loop {
        if requested() == CANCEL {
            return Ok(());
        }
        if let Some(text) = tui.submitted() {
            emit(DictationEvent::Text { text, done: true });
            return failed.map_or(Ok(()), Err);
        }
        let rows = tui.rows();
        if let Some(text) = composer(&rows).filter(|text| !text.is_empty() && *text != heard && !sent) {
            heard = text;
            emit(DictationEvent::Text { text: heard.clone(), done: false });
        }
        let status = status(rows);
        failed = failed.or_else(|| failure(&status));
        let recording = shows(&status, RECORDING);
        if recording || shows(&status, &["ranscribing"]) {
            busy = Instant::now();
        }
        // O CLI para sozinho depois de um tempo sem ouvir nada, ou numa falha, e deixa o texto no campo.
        let own_stop = shows(&status, &["dictation stopped"]) || busy.elapsed() > SETTLED;
        if stopping.is_none() && (own_stop || requested() == STOP) {
            // Com o microfone já fechado, a tecla o abriria de novo.
            if recording && !own_stop {
                tui.press(" ")?;
            }
            stopping = Some(Instant::now());
            busy = Instant::now();
        }
        if let Some(since) = stopping {
            if !sent && busy.elapsed() > SETTLED {
                if heard.is_empty() {
                    return failed.map_or(Ok(()), Err);
                }
                // Frase curta demais para o CLI enviar sozinho: Enter a entrega ao hook.
                tui.press("\r")?;
                sent = true;
            }
            if since.elapsed() > FINISH_TIMEOUT {
                return Err(AppError("O Claude Code não terminou a transcrição.".into()));
            }
        }
        tui.alive()?;
        std::thread::sleep(TICK);
    }
}

/// O usuário trocou a tecla do ditado no Claude Code: o Lume aperta a padrão, espaço.
fn custom_key(config_dir: Option<&str>) -> bool {
    let dir = config_dir.map(PathBuf::from).or_else(|| Some(dirs::home_dir()?.join(".claude")));
    dir.and_then(|dir| std::fs::read_to_string(dir.join("keybindings.json")).ok()).is_some_and(|keys| keys.contains("voice:pushToTalk"))
}

/// Motivo mostrado na tela quando o microfone não abre.
fn reason(rows: &[String]) -> Option<&str> {
    let about = |row: &&String| {
        let row = row.to_lowercase();
        ["voice", "microphone", "dictation"].iter().any(|word| row.contains(word))
    };
    rows.iter().rev().find(about).map(|row| row.trim())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::account::sample;

    fn lines(text: &str) -> Vec<String> {
        text.lines().map(Into::into).collect()
    }

    #[test]
    fn le_o_campo_e_ignora_o_exemplo() {
        assert_eq!(composer(&lines("❯ antigo\n────\n❯ olá, tudo\n  bem? ▃\n────\n  ● REC")).unwrap(), "olá, tudo bem?");
        assert_eq!(composer(&lines("────\n❯ Try \"write a test\"\n────")).unwrap(), "");
        assert_eq!(composer(&lines("────\n> pode\n────")).unwrap(), "pode");
        assert_eq!(composer(&lines(" Trust this folder?\n ❯ No, exit")), None);
    }

    #[test]
    fn passa_pelas_telas_iniciais_sem_abrir_login() {
        assert_eq!(intro_key(&lines("Trust this folder?\n ❯ No, exit\n   Yes, I trust this folder")).unwrap(), Some("\x1b[B"));
        assert_eq!(intro_key(&lines("Trust this folder?\n   No, exit\n ❯ Yes, I trust this folder")).unwrap(), Some("\r"));
        assert_eq!(intro_key(&lines("carregando")).unwrap(), None);
        assert!(intro_key(&lines("Select login method:\n ❯ 1. Claude account")).is_err());
    }

    #[test]
    fn prefere_o_login_do_computador() {
        let mut isolated = sample("isolada", 0);
        isolated.config_dir = Some("/perfis/a".into());
        let mut other = sample("chatgpt", 0);
        other.provider = Provider::ChatGpt;
        let all = [isolated, other, sample("computador", 5)];
        assert_eq!(account(&all).unwrap().id, "computador");
        assert_eq!(account(&all[..2]).unwrap().id, "isolada");
        assert!(account(&all[1..2]).is_none());
    }

    #[test]
    fn o_que_foi_dito_nao_passa_por_aviso_do_cli() {
        let screen = |notice: &str| status(lines(&format!("────\n❯ listening em RECIFE, lost the connection\n────\n{notice}")));
        assert!(!shows(&screen(""), RECORDING));
        assert!(failure(&screen("")).is_none());
        assert!(shows(&screen("  ● REC · tap to send"), RECORDING));
        let AppError(message) = failure(&screen("  ? for shortcuts      dictation stopped: lost the connection")).unwrap();
        assert!(message.ends_with("ditado: dictation stopped: lost the connection"));
    }

    #[test]
    fn percebe_a_tecla_do_ditado_trocada() {
        let dir = std::env::temp_dir().join(format!("lume-keys-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!custom_key(dir.to_str()));
        std::fs::write(dir.join("keybindings.json"), r#"{"bindings":[{"context":"Chat","bindings":{"meta+k":"voice:pushToTalk"}}]}"#).unwrap();
        assert!(custom_key(dir.to_str()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Imita a tela do Claude Code: `$PHRASE` é o que ele "ouve"; com `$AUTO`, envia sozinho ao parar.
    #[cfg(unix)]
    const FAKE: &str = r#"#!/bin/sh
stty raw -echo
key() { dd bs=1 count=1 2>/dev/null; }
draw() { printf '\033[2J\033[H──────\r\n❯ %s\r\n──────\r\n  %s' "$1" "$2"; }
send() { printf '{"prompt":"%s"}' "$PHRASE" > "$LUME_VOICE_FILE"; }
printf '\033[2J\033[HTrust this folder?\r\n ❯ No, exit\r\n   Yes, I trust this folder'
[ "$(dd bs=3 count=1 2>/dev/null)" = "$(printf '\033[B')" ] || exit 1
printf '\033[2J\033[HTrust this folder?\r\n   No, exit\r\n ❯ Yes, I trust this folder'
key >/dev/null
draw 'Try "write a test"' ''
[ "$(key)" = " " ] || exit 1
draw '' 'listening… · tap to send'
sleep 0.2
draw "$PARTIAL" '● REC · tap to send'
if [ "$AUTO" = lost ]; then
  draw "$PARTIAL" 'Voice stream error: x'
  [ "$(key)" = "$(printf '\r')" ] || exit 1
  send
  sleep 20
fi
[ "$(key)" = " " ] || exit 1
draw "$PARTIAL" 'Transcribing…'
sleep 0.2
draw "$PHRASE" ''
[ -n "$AUTO" ] || [ -z "$PHRASE" ] || key >/dev/null
[ -z "$PHRASE" ] || send
sleep 20
"#;

    #[cfg(unix)]
    fn run_fake(partial: &str, phrase: &str, auto: &str, ask: u8) -> (AppResult<()>, Vec<DictationEvent>) {
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::temp_dir().join(format!("lume-fake-claude-{}", uuid::Uuid::new_v4()));
        let vars = format!("#!/bin/sh\nPARTIAL='{partial}'\nPHRASE='{phrase}'\nAUTO='{auto}'\n");
        std::fs::write(&path, FAKE.replacen("#!/bin/sh\n", &vars, 1)).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let request = AtomicU8::new(RUN);
        let events = Mutex::new(vec![]);
        let result = dictate(&path, None, "/tmp", &request, &|event| {
            // Para quando ouve algo; sem nada dito, logo que o microfone abre.
            if matches!(event, DictationEvent::Text { .. }) || partial.is_empty() {
                request.store(ask, Ordering::Relaxed);
            }
            events.lock().unwrap().push(event);
        });
        let _ = std::fs::remove_file(&path);
        (result, events.into_inner().unwrap())
    }

    #[test]
    #[cfg(unix)]
    fn dita_do_comeco_ao_fim() {
        let text = |text: &str, done| DictationEvent::Text { text: text.into(), done };
        std::thread::scope(|scope| {
            // Frase longa: o CLI envia sozinho e o hook entrega.
            scope.spawn(|| {
                let (result, events) = run_fake("crie uma", "Crie uma tela de login.", "1", STOP);
                result.unwrap();
                assert_eq!(events[..2], [DictationEvent::Listening, text("crie uma", false)]);
                assert_eq!(events.last(), Some(&text("Crie uma tela de login.", true)));
            });
            // Frase curta: fica no campo até o Enter do Lume.
            scope.spawn(|| {
                let (result, events) = run_fake("po", "Pode.", "", STOP);
                result.unwrap();
                assert_eq!(events.last(), Some(&text("Pode.", true)));
            });
            // Nada foi dito.
            scope.spawn(|| {
                let (result, events) = run_fake("", "", "", STOP);
                result.unwrap();
                assert_eq!(events, [DictationEvent::Listening]);
            });
            // O CLI fecha o microfone numa falha: o texto fica, e o motivo aparece.
            scope.spawn(|| {
                let (result, events) = run_fake("listening", "listening", "lost", RUN);
                assert!(result.is_err_and(|AppError(message)| message.contains("Voice stream error")));
                assert_eq!(events.last(), Some(&text("listening", true)));
            });
            // Descartado: nada chega depois.
            scope.spawn(|| {
                let (result, events) = run_fake("crie uma", "Crie uma tela.", "1", CANCEL);
                result.unwrap();
                assert_eq!(events, [DictationEvent::Listening, text("crie uma", false)]);
            });
        });
    }

    /// Com o Claude Code real, sem abrir o microfone: a tela abre e o hook barra o envio.
    #[test]
    #[ignore]
    fn o_hook_barra_o_envio_no_cli_real() {
        let dir = std::env::temp_dir().join("lume-teste-do-ditado");
        std::fs::create_dir_all(&dir).unwrap();
        let mut tui = Tui::open(&super::super::find_cli().unwrap(), None, dir.to_str().unwrap()).unwrap();
        // Com acento: o texto passa pelo terminal e pelo hook sem perder a codificação.
        let wait = |ready: &dyn Fn() -> bool| {
            let started = Instant::now();
            while !ready() {
                assert!(started.elapsed() < READY_TIMEOUT, "o CLI não respondeu");
                std::thread::sleep(TICK);
            }
        };
        assert!(tui.ready(|| false).unwrap_or_else(|AppError(e)| panic!("{e}\n{}", tui.rows().join("\n"))));
        assert_eq!(composer(&tui.rows()).unwrap(), "");
        std::thread::sleep(KEY_PAUSE);
        tui.press("ditado com acentuação").unwrap();
        wait(&|| composer(&tui.rows()).as_deref() == Some("ditado com acentuação"));
        tui.press("\r").unwrap();
        wait(&|| tui.submitted().is_some());
        assert_eq!(tui.submitted().unwrap(), "ditado com acentuação");
    }
}
