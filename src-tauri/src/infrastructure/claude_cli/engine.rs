//! Motor de conversa que executa o Claude Code CLI oficial como processo filho.

use super::{command, stream::{parse_line, Observed}};
use crate::application::{ports::{ChatEngine, TurnListener}, TurnControl};
use crate::domain::chat::{needs_user, reference_note, Attachment, AttachmentKind, Injection, ARTIFACT_TOOL, PermissionDecision, SubagentStep, TurnEnd, TurnEvent, TurnRequest};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::{collections::{HashMap, HashSet}, path::PathBuf, process::Stdio};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{ChildStdin, Command},
};

const DENIED_MESSAGE: &str = "O usuário não autorizou esta ação.";
/// Esperando agentes em segundo plano, tanto tempo sem nenhuma saída do CLI fecha a entrada
/// de mensagens: se o aviso de fim de um agente se perder, o processo não fica preso esperando
/// o usuário. Fechar a entrada não interrompe agentes que ainda trabalham.
const BACKGROUND_IDLE: std::time::Duration = std::time::Duration::from_secs(10 * 60);
/// Com um pedido de autorização esperando por você, o prazo é maior, mas não infinito:
/// o vigia do turno está pausado. Perguntas e planos, que só você responde, não têm prazo,
/// a não ser num turno que ninguém acompanha.
const PERMISSION_IDLE: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// Quanto esperar, sem atividade, para fechar a entrada; None com uma pergunta (ou plano) esperando você.
/// `pending`: pedidos em aberto (id → ferramenta e argumentos).
fn idle_limit(pending: &HashMap<String, (String, String)>, unattended: bool) -> Option<std::time::Duration> {
    if !unattended && pending.values().any(|(tool, _)| needs_user(tool)) {
        None
    } else if pending.is_empty() {
        Some(BACKGROUND_IDLE)
    } else {
        Some(PERMISSION_IDLE)
    }
}

/// Variável (não documentada) que liga a ferramenta de artifacts no CLI sem tela.
const ARTIFACT_ENV: &str = "CLAUDE_CODE_ARTIFACT";

/// Aviso quando o turno precisa da ferramenta de artifacts e o CLI não a ofereceu.
pub const NO_ARTIFACT_TOOL: &str = "Esta versão do Claude Code não oferece o Claude Design (a ferramenta Artifact) na esteira. \
Atualize o Claude Code ou rode a execução sem o design.";

/// Ligada (`1`), o CLI não roda agentes nem comandos em segundo plano: o modelo espera cada um.
const NO_BACKGROUND_TASKS_ENV: &str = "CLAUDE_CODE_DISABLE_BACKGROUND_TASKS";

/// Desligada (`false`), o CLI não carrega os conectores da conta do claude.ai; os locais continuam.
const NO_ACCOUNT_CONNECTORS_ENV: &str = "ENABLE_CLAUDEAI_MCP_SERVERS";

/// O turno usa a ferramenta de artifacts: a etapa do Designer a exige e a conversa comum a oferece.
fn wants_artifacts(request: &TurnRequest) -> bool {
    request.artifacts || request.design
}

/// O CLI começou o turno sem a ferramenta de artifacts que o turno precisa. Um início sem a lista
/// de ferramentas não diz nada: o turno segue.
fn missing_artifacts(request: &TurnRequest, event: &TurnEvent) -> bool {
    matches!(event, TurnEvent::Environment { tools, .. }
        if request.artifacts && !tools.is_empty() && !tools.iter().any(|t| t == ARTIFACT_TOOL))
}

/// Acima disso, as instruções extras não cabem com folga na linha de comando do Windows
/// (32 767 unidades UTF-16 no total, contando os outros argumentos).
const INLINE_SYSTEM_MAX: usize = 16_000;
/// Arquivo de instruções mais velho que isso sobrou de um turno que não terminou (app fechado à força).
const STALE_SYSTEM_FILE: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

/// Só no Windows e com texto longo as instruções vão por arquivo: a opção de arquivo pode faltar
/// num Claude Code antigo, e fora disso a linha de comando dá conta.
fn needs_system_file(text: &str, windows: bool) -> bool {
    windows && text.encode_utf16().count() > INLINE_SYSTEM_MAX
}

/// Instruções extras do turno num arquivo temporário, apagado quando o turno acaba. Como argumento,
/// um diálogo longo estoura o limite da linha de comando do Windows (os error 206).
struct SystemFile(PathBuf);

impl SystemFile {
    fn write(text: &str) -> std::io::Result<SystemFile> {
        // O processo do CLI roda em outra pasta: o caminho precisa ser absoluto.
        let dir = std::path::absolute(std::env::temp_dir())?;
        remove_stale_system_files(&dir);
        let path = dir.join(format!("lume-system-{}.txt", uuid::Uuid::new_v4()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        // O diálogo é privado: só o próprio usuário lê o arquivo.
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        std::io::Write::write_all(&mut options.open(&path)?, text.as_bytes())?;
        Ok(SystemFile(path))
    }
}

/// Apaga arquivos de instruções que sobraram de turnos interrompidos à força.
fn remove_stale_system_files(dir: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let ours = name.to_string_lossy().starts_with("lume-system-");
        let old = entry.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age > STALE_SYSTEM_FILE);
        if ours && old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

impl Drop for SystemFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub struct ClaudeCliEngine {
    cli: PathBuf,
}

impl ClaudeCliEngine {
    pub fn new(cli: PathBuf) -> Self {
        ClaudeCliEngine { cli }
    }

    /// `system_file`: as instruções extras do turno (`extra_system`), quando foram gravadas em arquivo.
    fn command(&self, request: &TurnRequest, system_file: Option<&std::path::Path>) -> Command {
        let mut cmd = command(&self.cli, request.config_dir.as_deref());
        // Sem isto o CLI conecta os conectores em segundo plano e a mensagem chega ao modelo
        // antes deles: o assistente responde que não tem o Jira, o Gmail etc.
        cmd.env("MCP_CONNECTION_NONBLOCKING", "false");
        cmd.args([
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            // Ecoa cada mensagem do usuário quando é lida: é como se sabe que uma
            // mensagem mandada no meio do turno entrou na conversa.
            "--replay-user-messages",
            "--include-partial-messages",
            "--forward-subagent-text",
            "--model",
            &request.model,
            "--tools",
            &request.tools,
            "--effort",
            &request.effort,
        ]);
        if !request.account_connectors {
            cmd.env(NO_ACCOUNT_CONNECTORS_ENV, "false");
        }
        if !request.background_tasks {
            cmd.env(NO_BACKGROUND_TASKS_ENV, "1");
        }
        if wants_artifacts(request) {
            // Sem tela, o CLI não oferece a ferramenta de artifacts (e o Claude Design) a não ser com esta variável.
            cmd.env(ARTIFACT_ENV, "1");
        }
        if request.design {
            // Fora da esteira, todo uso do Artifact passa pelo app, em qualquer modo de permissão (a regra
            // `ask` vale até no bypassPermissions e no auto); o app aprova sozinho as consultas e, no modo de
            // aceitar edições (ou sem permissões), também o resto.
            cmd.args(["--settings", &format!(r#"{{"permissions":{{"ask":["{ARTIFACT_TOOL}"]}}}}"#)]);
        }
        if request.interactive {
            // O que não estiver liberado é perguntado ao app, que repassa ao usuário.
            cmd.args(["--permission-mode", &request.permission_mode, "--permission-prompt-tool", "stdio"]);
        }
        if !request.allowed_tools.is_empty() {
            cmd.arg("--allowedTools").arg(request.allowed_tools.join(","));
        }
        let denied: Vec<String> = request
            .denied_skills
            .iter()
            .map(|s| format!("Skill({s})"))
            .chain(request.denied_tools.iter().cloned())
            .collect();
        if !denied.is_empty() {
            cmd.arg("--disallowedTools").arg(denied.join(","));
        }
        if let Some(config) = &request.mcp_config {
            cmd.args(["--mcp-config", config]);
        }
        if let Some(session) = &request.resume {
            cmd.args(["--resume", session]);
        }
        if let Some(file) = system_file {
            cmd.arg("--append-system-prompt-file").arg(file);
        } else if let Some(system) = &request.extra_system {
            cmd.args(["--append-system-prompt", system]);
        }
        for dir in &request.read_dirs {
            cmd.args(["--add-dir", dir]);
        }
        // A pasta dos arquivos grandes anexados, para a IA poder lê-los.
        for attachment in request.attachments.iter().filter(|a| a.kind == AttachmentKind::Reference) {
            if let Some(dir) = std::path::Path::new(&attachment.data).parent() {
                cmd.arg("--add-dir").arg(dir);
            }
        }
        cmd.current_dir(&request.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }
}

/// Bloco de conteúdo de um anexo, no formato da API de mensagens.
fn attachment_block(attachment: &Attachment) -> Value {
    let source = json!({ "type": "base64", "media_type": attachment.media_type, "data": attachment.data });
    match attachment.kind {
        AttachmentKind::Text => json!({ "type": "text", "text": format!("Arquivo anexado — {}:\n{}", attachment.name, attachment.data) }),
        AttachmentKind::Image => json!({ "type": "image", "source": source }),
        AttachmentKind::Pdf => json!({ "type": "document", "source": source }),
        AttachmentKind::Reference => json!({ "type": "text", "text": reference_note(attachment) }),
    }
}

/// Mensagem do usuário: só o texto, ou os anexos seguidos do texto.
fn user_message(request: &TurnRequest) -> Value {
    json!({ "type": "user", "message": { "role": "user", "content": user_content(&request.prompt, &request.attachments) } })
}

/// Mensagem mandada durante o turno; o `uuid` volta no eco quando o CLI a lê.
fn injected_message(injection: &Injection) -> Value {
    json!({
        "type": "user",
        "uuid": injection.id,
        "message": { "role": "user", "content": user_content(&injection.prompt, &injection.attachments) }
    })
}

fn user_content(prompt: &str, attachments: &[Attachment]) -> Value {
    if attachments.is_empty() {
        return json!(prompt);
    }
    let mut blocks: Vec<Value> = attachments.iter().map(attachment_block).collect();
    blocks.push(json!({ "type": "text", "text": prompt }));
    Value::Array(blocks)
}

async fn write_line(stdin: &mut Option<ChildStdin>, message: Value) {
    if let Some(pipe) = stdin {
        let _ = pipe.write_all(format!("{message}\n").as_bytes()).await;
        let _ = pipe.flush().await;
    }
}

/// Resposta a um pedido de autorização, no formato do protocolo de controle.
/// Respostas a perguntas entram nos argumentos (`answers`); a aprovação de um
/// plano pode trocar o modo da sessão (`updatedPermissions`).
fn permission_response(decision: &PermissionDecision, input: &str) -> Value {
    let response = if decision.allow {
        let mut input: Value = serde_json::from_str(input).unwrap_or(Value::Null);
        if !decision.answers.is_empty() {
            let answers: serde_json::Map<String, Value> =
                decision.answers.iter().map(|(q, a)| (q.clone(), Value::String(a.clone()))).collect();
            input["answers"] = Value::Object(answers);
        }
        let mut response = json!({ "behavior": "allow", "updatedInput": input });
        if let Some(mode) = &decision.next_mode {
            response["updatedPermissions"] = json!([{ "type": "setMode", "mode": mode, "destination": "session" }]);
        }
        response
    } else {
        let message = decision.feedback.as_deref().map(str::trim).filter(|f| !f.is_empty()).unwrap_or(DENIED_MESSAGE);
        json!({ "behavior": "deny", "message": message })
    };
    json!({
        "type": "control_response",
        "response": { "subtype": "success", "request_id": decision.request_id, "response": response }
    })
}

/// Pedido de controle que manda para segundo plano a tarefa iniciada por uma chamada de ferramenta.
fn background_request(tool_id: &str) -> Value {
    json!({
        "type": "control_request",
        "request_id": format!("background-{tool_id}"),
        "request": { "subtype": "background_tasks", "tool_use_id": tool_id }
    })
}

#[async_trait]
impl ChatEngine for ClaudeCliEngine {
    async fn run_turn(
        &self,
        request: &TurnRequest,
        control: &mut TurnControl,
        on_event: TurnListener<'_>,
    ) -> TurnEnd {
        let long_system = request.extra_system.as_deref().filter(|s| needs_system_file(s, cfg!(windows)));
        let system_file = match long_system.map(SystemFile::write).transpose() {
            Ok(file) => file,
            Err(e) => return TurnEnd::Failed(format!("Não foi possível preparar as instruções do Claude Code: {e}")),
        };
        let mut child = match self.command(request, system_file.as_ref().map(|f| f.0.as_path())).spawn() {
            Ok(child) => child,
            Err(e) => return TurnEnd::Failed(format!("Não foi possível iniciar o Claude Code: {e}")),
        };

        // O stdin fica aberto durante o turno para responder autorizações;
        // fechá-lo, ao receber o resultado, encerra o processo.
        let mut stdin = child.stdin.take();
        write_line(&mut stdin, user_message(request)).await;

        let stderr = child.stderr.take().map(|mut pipe| {
            tokio::spawn(async move {
                let mut text = String::new();
                let _ = pipe.read_to_string(&mut text).await;
                text
            })
        });
        let Some(stdout) = child.stdout.take() else {
            return TurnEnd::Failed("Não foi possível ler a saída do Claude Code.".into());
        };

        let mut lines = BufReader::new(stdout).lines();
        let mut observed = Observed::default();
        // Pedidos de autorização em aberto: id → ferramenta e argumentos originais dela.
        let mut pending: HashMap<String, (String, String)> = HashMap::new();
        // Mensagens mandadas durante o turno que o CLI ainda não leu.
        let mut unread: HashSet<String> = HashSet::new();
        // Subagentes em segundo plano ainda trabalhando: com eles, o processo segue vivo
        // depois da resposta e continua aceitando mensagens do usuário.
        let mut background: HashSet<String> = HashSet::new();
        // Chamadas que já devolveram resultado: pedir segundo plano para elas não teria resposta
        // e deixaria o processo esperando por uma tarefa que já acabou.
        let mut finished: HashSet<String> = HashSet::new();
        // A resposta terminou e o processo segue vivo só pelos agentes em segundo plano.
        let mut awaiting = false;
        loop {
            let idle = idle_limit(&pending, control.unattended);
            tokio::select! {
                _ = control.cancel.notified() => {
                    let _ = child.kill().await;
                    return TurnEnd::Cancelled;
                }
                // Reinicia a cada volta do laço: conta o tempo desde a última atividade.
                // Um pedido de autorização esperando por você espera mais: fechar a entrada o cancelaria.
                _ = tokio::time::sleep(idle.unwrap_or_default()), if idle.is_some() && awaiting && stdin.is_some() && unread.is_empty() => {
                    stdin = None;
                }
                Some(decision) = control.decisions.recv() => {
                    if let Some((_, input)) = pending.remove(&decision.request_id) {
                        write_line(&mut stdin, permission_response(&decision, &input)).await;
                    }
                }
                Some((tool_id, ack)) = control.backgrounds.recv() => {
                    // Como o Ctrl+B do terminal, só para esta chamada: ela devolve na hora e o
                    // turno segue; o processo fica vivo até a tarefa avisar que terminou.
                    // Sem segundo plano (etapa da esteira), recusa: a resposta final mataria a tarefa.
                    let open = request.background_tasks && stdin.is_some() && !finished.contains(&tool_id);
                    if open {
                        write_line(&mut stdin, background_request(&tool_id)).await;
                        background.insert(tool_id);
                    }
                    let _ = ack.send(open);
                }
                Some((injection, ack)) = control.injections.recv() => {
                    // Depois do resultado sem nada por ler, o stdin já fechou e o processo está saindo.
                    let open = stdin.is_some();
                    if open {
                        write_line(&mut stdin, injected_message(&injection)).await;
                        unread.insert(injection.id);
                    }
                    let _ = ack.send(open);
                }
                line = lines.next_line() => {
                    let Ok(Some(line)) = line else { break };
                    let mut stop = false;
                    for event in parse_line(&line) {
                        if missing_artifacts(request, &event) {
                            let _ = child.kill().await;
                            return TurnEnd::Failed(NO_ARTIFACT_TOOL.into());
                        }
                        match &event {
                            TurnEvent::Permission { request_id, tool, input, .. } => {
                                pending.insert(request_id.clone(), (tool.clone(), input.clone()));
                            }
                            TurnEvent::PermissionCancelled(request_id) => {
                                pending.remove(request_id);
                            }
                            // Só interessa o eco das mensagens mandadas no meio do turno.
                            TurnEvent::UserRead(id) if !unread.remove(id) => continue,
                            // Um comando do terminal em segundo plano também segura o processo: quando ele
                            // termina, o agente volta a trabalhar e pode precisar pedir autorização.
                            TurnEvent::Subagent { parent, step: SubagentStep::Started { background: true, .. } }
                            | TurnEvent::ToolTask(parent, true) => {
                                background.insert(parent.clone());
                            }
                            TurnEvent::Subagent { parent, step: SubagentStep::Finished { .. } } => {
                                background.remove(parent);
                                finished.insert(parent.clone());
                            }
                            // Só conta como acabada se não foi para segundo plano (aí o resultado vem na hora).
                            TurnEvent::ToolResult { id, .. } if !background.contains(id) => {
                                finished.insert(id.clone());
                            }
                            _ => {}
                        }
                        // Uma mensagem que chegou no fim vira mais uma resposta no mesmo processo; e,
                        // com agentes em segundo plano, o usuário segue conversando enquanto eles trabalham.
                        // Quando o último termina, o CLI responde ao aviso dele e o turno fecha nesse resultado.
                        // A resposta a um aviso de tarefa só fecha o turno depois da resposta ao usuário (é como o
                        // turno acaba quando o último agente em segundo plano termina). Antes dela, é o CLI
                        // respondendo a um aviso ao retomar a sessão: a mensagem do usuário ainda vai ser lida,
                        // e fechar a entrada aqui cancelaria todos os pedidos de autorização dela.
                        let answered = matches!(event, TurnEvent::Result { from_task, .. } if !from_task || awaiting) && unread.is_empty();
                        observed.record(&event);
                        // Limite ou login vencido não espera os agentes em segundo plano: eles usam a
                        // mesma conta e também parariam. O turno acaba aqui e a próxima conta assume.
                        let blocked = answered && observed.hit_wall();
                        // Sem segundo plano (etapa da esteira), a resposta final encerra o turno mesmo
                        // com algum agente ainda marcado como ativo: a etapa não fica esperando por ele.
                        let done = answered && !request.background_tasks;
                        let waiting = answered && !background.is_empty() && !blocked && !done;
                        if answered {
                            awaiting = waiting;
                            if !waiting {
                                stdin = None;
                            }
                        }
                        on_event(&event);
                        if (blocked || done) && !background.is_empty() {
                            let _ = child.kill().await;
                            stop = true;
                            break;
                        }
                        if waiting {
                            // O que veio até aqui já foi gravado; o fim do turno traz só o que vier depois.
                            observed.streamed.clear();
                            on_event(&TurnEvent::AwaitingBackground);
                        }
                    }
                    if stop {
                        break;
                    }
                }
            }
        }

        let _ = child.wait().await;
        let stderr = match stderr {
            Some(task) => task.await.unwrap_or_default(),
            None => String::new(),
        };
        observed.into_end(&stderr)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::claude_cli::find_cli;

    fn request(prompt: &str, resume: Option<String>) -> TurnRequest {
        TurnRequest {
            provider: crate::domain::account::Provider::Claude,
            config_dir: None,
            cwd: std::env::temp_dir().to_string_lossy().into_owned(),
            model: "haiku".into(),
            resume,
            prompt: prompt.into(),
            attachments: vec![],
            extra_system: None,
            tools: "WebSearch,WebFetch,Skill".into(),
            effort: "low".into(),
            permission_mode: "manual".into(),
            interactive: false,
            denied_skills: vec![],
            denied_tools: vec![],
            mcp_config: None,
            allowed_tools: vec![],
            read_dirs: vec![],
            mcp_servers: vec![],
            artifacts: false,
            design: false,
            account_connectors: true,
            background_tasks: true,
            chat: false,
        }
    }

    #[test]
    fn pergunta_em_aberto_nao_fecha_a_entrada() {
        let mut pending = HashMap::new();
        assert_eq!(idle_limit(&pending, false), Some(BACKGROUND_IDLE));
        pending.insert("b".to_owned(), ("Bash".to_owned(), "{}".to_owned()));
        assert_eq!(idle_limit(&pending, false), Some(PERMISSION_IDLE));
        pending.insert("q".to_owned(), ("AskUserQuestion".to_owned(), "{}".to_owned()));
        assert_eq!(idle_limit(&pending, false), None);
        assert_eq!(idle_limit(&pending, true), Some(PERMISSION_IDLE), "numa tarefa agendada, tem prazo");
    }

    fn engine() -> ClaudeCliEngine {
        ClaudeCliEngine::new(find_cli().expect("Claude Code instalado"))
    }

    #[tokio::test]
    #[ignore = "consome uso da conta real e publica um design privado no Claude Design"]
    async fn real_cli_publishes_a_design_without_a_screen() {
        use crate::domain::pipeline::parse_design_url;
        let mut req = request(
            "Chame a ferramenta Artifact com action \"quickstart\" e intent \"design\" e siga o que ela indicar para criar, a partir \
             do tipo Design, um design bem simples chamado \"Teste do Lume\": um cartão com o título \"Exportar CSV\" e um botão. \
             Termine com a linha `DESIGN: <link do artifact>`.",
            None,
        );
        req.model = "sonnet".into();
        req.tools = "default".into();
        req.allowed_tools = vec![ARTIFACT_TOOL.into()];
        req.artifacts = true;
        let end = engine().run_turn(&req, &mut TurnControl::new().0, &mut |_| {}).await;
        let TurnEnd::Done { text, .. } = end else { panic!("{end:?}") };
        eprintln!("{text}");
        assert!(parse_design_url(&text).is_some(), "o Designer devolve o link do design");
    }

    #[test]
    fn extra_instructions_go_in_a_file_that_is_gone_after_the_turn() {
        let dialogue = "Usuário: oi\n\n".repeat(5_000);
        let file = SystemFile::write(&dialogue).unwrap();
        let path = file.0.clone();
        let req = request("oi", None);
        let args: Vec<String> = ClaudeCliEngine::new("claude".into()).command(&req, Some(&path)).as_std().get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(args.windows(2).any(|w| w[0] == "--append-system-prompt-file" && w[1] == path.to_string_lossy()));
        assert!(args.iter().all(|a| a.len() < 1_000), "o diálogo não vai na linha de comando");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), dialogue);
        drop(file);
        assert!(!path.exists(), "o arquivo some com o turno");

        assert!(needs_system_file(&dialogue, true));
        assert!(!needs_system_file(&dialogue, false), "fora do Windows, a linha de comando dá conta");
        assert!(!needs_system_file("Seja breve.", true), "texto curto segue na linha de comando, como num CLI antigo");
        let inline = TurnRequest { extra_system: Some("Seja breve.".into()), ..req };
        let args: Vec<String> = ClaudeCliEngine::new("claude".into()).command(&inline, None).as_std().get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(args.windows(2).any(|w| w[0] == "--append-system-prompt" && w[1] == "Seja breve."));
    }

    #[test]
    fn account_connectors_are_left_out_only_when_the_turn_says_so() {
        let off = |req: &TurnRequest| {
            let cmd = ClaudeCliEngine::new("claude".into()).command(req, None);
            cmd.as_std().get_envs().any(|(k, v)| k == NO_ACCOUNT_CONNECTORS_ENV && v.is_some_and(|v| v == "false"))
        };
        let mut req = request("oi", None);
        assert!(!off(&req));
        req.account_connectors = false;
        assert!(off(&req));
    }

    #[test]
    fn artifacts_are_turned_on_only_when_the_turn_allows_them() {
        let env = |req: &TurnRequest| {
            let cmd = ClaudeCliEngine::new("claude".into()).command(req, None);
            cmd.as_std().get_envs().any(|(k, v)| k == ARTIFACT_ENV && v.is_some_and(|v| v == "1"))
        };
        let mut req = request("oi", None);
        req.allowed_tools = vec![ARTIFACT_TOOL.into()];
        assert!(!env(&req), "liberar o Artifact numa conversa qualquer não liga a variável");
        req.artifacts = true;
        assert!(env(&req), "a etapa do Designer liga a variável");
        let offered = TurnRequest { artifacts: false, design: true, ..req.clone() };
        assert!(env(&offered), "a conversa comum oferece o Claude Design");
        let args = |req: &TurnRequest| ClaudeCliEngine::new("claude".into()).command(req, None).as_std().get_args().map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>();
        assert!(args(&offered).windows(2).any(|w| w[0] == "--settings" && w[1] == r#"{"permissions":{"ask":["Artifact"]}}"#), "fora da esteira, o Artifact sempre pergunta");
        assert!(!args(&req).iter().any(|a| a == "--settings"), "a etapa do Designer publica sem perguntar");

        let init = |tools: &[&str]| TurnEvent::Environment { skills: vec![], connectors: vec![], tools: tools.iter().map(|t| (*t).to_owned()).collect() };
        assert!(missing_artifacts(&req, &init(&["Read"])), "pediu e o CLI não ofereceu: a etapa para com aviso claro");
        assert!(!missing_artifacts(&req, &init(&["Read", "Artifact"])));
        assert!(!missing_artifacts(&req, &init(&[])), "início sem a lista de ferramentas não para o turno");
        assert!(!missing_artifacts(&request("oi", None), &init(&["Read"])), "turno sem artifacts não confere nada");
        assert!(!missing_artifacts(&offered, &init(&["Read"])), "na conversa comum, sem a ferramenta o turno segue");
    }

    #[test]
    fn permission_response_echoes_input_when_allowed() {
        let allow = PermissionDecision::new("r1", true);
        let v = permission_response(&allow, r#"{"file_path":"a.txt"}"#);
        assert_eq!(v["response"]["request_id"], "r1");
        assert_eq!(v["response"]["response"]["behavior"], "allow");
        assert_eq!(v["response"]["response"]["updatedInput"]["file_path"], "a.txt");
        assert!(v["response"]["response"].get("updatedPermissions").is_none());

        let deny = PermissionDecision::new("r2", false);
        assert_eq!(permission_response(&deny, "{}")["response"]["response"]["behavior"], "deny");
        assert_eq!(permission_response(&deny, "{}")["response"]["response"]["message"], DENIED_MESSAGE);
    }

    #[test]
    fn refusal_with_feedback_tells_the_agent_what_to_change() {
        let mut deny = PermissionDecision::new("r1", false);
        deny.feedback = Some("  Passo 2: use a tabela nova.  ".into());
        assert_eq!(permission_response(&deny, "{}")["response"]["response"]["message"], "Passo 2: use a tabela nova.");
        deny.feedback = Some("   ".into());
        assert_eq!(permission_response(&deny, "{}")["response"]["response"]["message"], DENIED_MESSAGE, "texto vazio vale o aviso padrão");
    }

    /// Formatos conferidos com o CLI 2.1.323: respostas em `answers`; plano aprovado troca o modo.
    #[test]
    fn answers_and_plan_approval_follow_the_control_protocol() {
        let mut answer = PermissionDecision::new("r1", true);
        answer.answers = vec![("Qual cor?".into(), "Azul".into())];
        let v = permission_response(&answer, r#"{"questions":[{"question":"Qual cor?"}]}"#);
        let updated = &v["response"]["response"]["updatedInput"];
        assert_eq!(updated["questions"][0]["question"], "Qual cor?");
        assert_eq!(updated["answers"]["Qual cor?"], "Azul");

        let mut plan = PermissionDecision::new("r2", true);
        plan.next_mode = Some("acceptEdits".into());
        let v = permission_response(&plan, r##"{"plan":"# Plano"}"##);
        assert_eq!(v["response"]["response"]["updatedInput"]["plan"], "# Plano");
        assert_eq!(v["response"]["response"]["updatedPermissions"][0]["mode"], "acceptEdits");
    }

    #[test]
    fn user_message_puts_attachments_before_the_text() {
        let mut req = request("resuma", None);
        assert_eq!(user_message(&req)["message"]["content"], "resuma");

        req.attachments = vec![
            Attachment::text("nota.md", "olá"),
            Attachment { name: "foto.png".into(), kind: AttachmentKind::Image, media_type: "image/png".into(), data: "AAAA".into() },
        ];
        let content = &user_message(&req)["message"]["content"];
        assert_eq!(content[0]["text"], "Arquivo anexado — nota.md:\nolá");
        assert_eq!((content[1]["type"].as_str(), content[1]["source"]["media_type"].as_str()), (Some("image"), Some("image/png")));
        assert_eq!(content[2]["text"], "resuma");
    }

    #[tokio::test]
    #[ignore = "consome uso da conta real"]
    async fn real_cli_reads_attached_text_and_image() {
        // PNG 1x1 vermelho.
        let pixel = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFBQIAX8jx0gAAAABJRU5ErkJggg==";
        let mut req = request("Qual é a senha do arquivo anexado e qual a cor predominante da imagem? Responda em uma linha.", None);
        req.attachments = vec![
            Attachment::text("segredo.txt", "A senha é abacaxi-72."),
            Attachment { name: "cor.png".into(), kind: AttachmentKind::Image, media_type: "image/png".into(), data: pixel.into() },
        ];
        let end = engine().run_turn(&req, &mut TurnControl::new().0, &mut |_| {}).await;
        let TurnEnd::Done { text, .. } = end else { panic!("turno falhou: {end:?}") };
        assert!(text.contains("abacaxi-72"), "leu o texto anexado: {text}");
        assert!(text.to_lowercase().contains("vermelh"), "viu a imagem: {text}");
    }

    #[tokio::test]
    #[ignore = "consome uso da conta real"]
    async fn real_cli_reads_messages_sent_during_the_turn() {
        let mut req = request("Use a ferramenta Bash para rodar: sleep 6; echo pronto. Depois responda em uma frase.", None);
        req.tools = "Bash".into();
        req.allowed_tools = vec!["Bash".into()];
        let (mut control, _handle) = TurnControl::new();
        let (inject, injections) = tokio::sync::mpsc::unbounded_channel();
        control.injections = injections;
        let sender = tokio::spawn(async move {
            let mut accepted = vec![];
            for (delay, id, text) in [(3, "11111111-1111-4111-8111-111111111111", "Ao final, diga também a palavra BANANA.")] {
                tokio::time::sleep(std::time::Duration::from_secs(delay)).await;
                let (ack, rx) = tokio::sync::oneshot::channel();
                let injection = Injection { id: id.into(), prompt: text.into(), attachments: vec![] };
                inject.send((injection, ack)).unwrap();
                accepted.push(rx.await.unwrap_or(false));
            }
            accepted
        });
        let mut read = vec![];
        let end = engine().run_turn(&req, &mut control, &mut |e| if let TurnEvent::UserRead(id) = e { read.push(id.clone()) }).await;
        assert_eq!(sender.await.unwrap(), [true]);
        assert_eq!(read, ["11111111-1111-4111-8111-111111111111"], "só o eco da mensagem mandada no meio do turno");
        let TurnEnd::Done { text, .. } = end else { panic!("turno falhou: {end:?}") };
        assert!(text.contains("BANANA"), "leu a mensagem: {text}");
    }

    #[tokio::test]
    #[ignore = "consome uso da conta real"]
    async fn real_cli_asks_permission_after_a_background_command_ends() {
        let dir = std::env::temp_dir().join(format!("lume-bg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut req = request(
            "Rode exatamente `sleep 8` com a ferramenta Bash usando run_in_background: true e responda só 'iniciado'. \
             Quando for avisado de que o comando terminou, rode exatamente `touch feito.txt` com a ferramenta Bash.",
            None,
        );
        req.cwd = dir.to_string_lossy().into_owned();
        req.tools = "Bash".into();
        req.interactive = true;
        req.allowed_tools = vec!["Bash(sleep:*)".into()];
        let (mut control, _handle) = TurnControl::new();
        let answer = control.answer.clone();
        let mut asked = vec![];
        let end = engine()
            .run_turn(&req, &mut control, &mut |e| {
                if let TurnEvent::Permission { request_id, input, .. } = e {
                    asked.push(input.clone());
                    answer.send(PermissionDecision::new(request_id, true)).unwrap();
                }
            })
            .await;
        let created = dir.join("feito.txt").exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(matches!(end, TurnEnd::Done { .. }), "{end:?}");
        assert!(asked.iter().any(|i| i.contains("touch")), "o pedido chegou depois do comando: {asked:?}");
        assert!(created, "a autorização foi entregue e o comando rodou");
    }

    #[tokio::test]
    #[ignore = "consome uso da conta real"]
    async fn real_cli_resumed_session_with_a_stopped_agent_still_asks_permission() {
        let dir = std::env::temp_dir().join(format!("lume-resume-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        // 1. Um agente em segundo plano fica trabalhando e o processo é encerrado depois da resposta.
        let mut req = request(
            "Lance um Agent com run_in_background true (subagent_type general-purpose) que roda `sleep 120` no Bash e responde ok. \
             Depois responda só 'lancei'.",
            None,
        );
        req.cwd = dir.to_string_lossy().into_owned();
        req.tools = "Bash,Agent".into();
        req.allowed_tools = vec!["Agent".into(), "Bash(sleep:*)".into()];
        let (mut control, _handle) = TurnControl::new();
        let cancel = control.cancel.clone();
        let mut session = None;
        engine()
            .run_turn(&req, &mut control, &mut |e| match e {
                TurnEvent::Session(id) => session = Some(id.clone()),
                TurnEvent::AwaitingBackground => cancel.notify_one(),
                _ => {}
            })
            .await;
        // 2. A retomada abre com o aviso do agente parado; o pedido de autorização tem que chegar.
        let mut req = request("Rode exatamente `touch feito.txt` com a ferramenta Bash e responda só FIM.", session);
        req.cwd = dir.to_string_lossy().into_owned();
        req.tools = "Bash".into();
        req.interactive = true;
        let (mut control, _handle) = TurnControl::new();
        let answer = control.answer.clone();
        let end = engine()
            .run_turn(&req, &mut control, &mut |e| {
                if let TurnEvent::Permission { request_id, .. } = e {
                    answer.send(PermissionDecision::new(request_id, true)).unwrap();
                }
            })
            .await;
        let created = dir.join("feito.txt").exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(matches!(end, TurnEnd::Done { .. }), "{end:?}");
        assert!(created, "a autorização foi entregue e o comando rodou");
    }

    #[tokio::test]
    #[ignore = "consome uso da conta real"]
    async fn real_cli_moves_a_running_command_to_the_background() {
        let mut req = request("Use a ferramenta Bash (sem run_in_background) para rodar: sleep 12; echo pronto. Quando o comando terminar, responda só com a palavra FIM.", None);
        req.tools = "Bash".into();
        req.allowed_tools = vec!["Bash".into()];
        let (mut control, _handle) = TurnControl::new();
        let (background, backgrounds) = tokio::sync::mpsc::unbounded_channel();
        control.backgrounds = backgrounds;
        let started = std::time::Instant::now();
        let mut results = vec![];
        let mut sent = false;
        let end = engine()
            .run_turn(&req, &mut control, &mut |e| match e {
                // Só o primeiro comando: o modelo pode rodar outros para esperar por ele.
                TurnEvent::ToolTask(id, _) if !sent => {
                    sent = true;
                    background.send((id.clone(), tokio::sync::oneshot::channel().0)).unwrap();
                }
                TurnEvent::ToolResult { output, .. } => results.push((started.elapsed().as_secs(), output.clone())),
                _ => {}
            })
            .await;
        eprintln!("resultados: {results:?}");
        let (secs, output) = results.first().expect("o Bash devolveu um resultado");
        assert!(*secs < 10 && output.contains("background"), "o resultado veio antes do fim do sleep ({secs} s): {output}");
        let TurnEnd::Done { text, .. } = end else { panic!("turno falhou: {end:?}") };
        assert!(text.contains("FIM"), "esperou o comando terminar: {text}");
    }

    #[tokio::test]
    #[ignore = "consome uso da conta real"]
    async fn real_cli_answers_a_message_that_arrives_at_the_end() {
        let req = request("Escreva um parágrafo de 4 frases sobre o mar.", None);
        let (mut control, _handle) = TurnControl::new();
        let (inject, injections) = tokio::sync::mpsc::unbounded_channel();
        control.injections = injections;
        let mut sent = false;
        let mut read = vec![];
        let mut inject = Some(inject);
        let end = engine()
            .run_turn(&req, &mut control, &mut |e| {
                // Manda assim que o texto começa a chegar: o CLI pode já ter terminado de responder.
                if let (TurnEvent::Delta(_), false) = (e, sent) {
                    sent = true;
                    let (ack, _rx) = tokio::sync::oneshot::channel();
                    let injection = Injection { id: "22222222-2222-4222-8222-222222222222".into(), prompt: "Agora diga apenas: BANANA".into(), attachments: vec![] };
                    let _ = inject.take().unwrap().send((injection, ack));
                }
                if let TurnEvent::UserRead(id) = e { read.push(id.clone()) }
            })
            .await;
        let TurnEnd::Done { text, .. } = end else { panic!("turno falhou: {end:?}") };
        assert_eq!(read.len(), 1, "a mensagem foi lida");
        assert!(text.contains("BANANA"), "respondeu à mensagem: {text}");
    }

    /// Usa o Claude Code real e a conta deste computador: `cargo test -- --ignored`.
    #[tokio::test]
    #[ignore = "consome uso da conta real"]
    async fn real_cli_answers_reports_usage_and_resumes() {
        let engine = engine();
        let mut events = vec![];
        let first = engine
            .run_turn(&request("Guarde o número 417. Responda apenas: ok", None), &mut TurnControl::new().0, &mut |e| {
                events.push(e.clone())
            })
            .await;
        let TurnEnd::Done { session_id: Some(session), .. } = first else { panic!("turno falhou: {first:?}") };
        assert!(events.iter().any(|e| matches!(e, TurnEvent::Delta(_))), "o texto chega em streaming");
        assert!(
            events.iter().any(|e| matches!(e, TurnEvent::Rate(r) if r.util_5h.is_some())),
            "o uso da conta é informado"
        );

        let second = engine
            .run_turn(
                &request("Qual número pedi para guardar? Responda só o número.", Some(session)),
                &mut TurnControl::new().0,
                &mut |_| {},
            )
            .await;
        let TurnEnd::Done { text, .. } = second else { panic!("retomada falhou: {second:?}") };
        assert!(text.contains("417"), "a conversa retomada mantém o contexto: {text}");
    }

    #[tokio::test]
    #[ignore = "consome uso da conta real"]
    async fn real_cli_loads_connectors_and_accepts_skill_rules() {
        let mut req = request("Responda apenas: ok", None);
        req.denied_skills = vec!["hyperframes-cli".into(), "pdf".into()];
        req.mcp_config = Some(
            r#"{"mcpServers":{"arquivos":{"command":"npx","args":["-y","@modelcontextprotocol/server-filesystem","/tmp"]}}}"#.into(),
        );
        req.allowed_tools.push("mcp__arquivos".into());
        let mut connectors = vec![];
        let end = engine()
            .run_turn(&req, &mut TurnControl::new().0, &mut |e| {
                if let TurnEvent::Environment { connectors: found, skills, .. } = e {
                    assert!(!skills.is_empty(), "o catálogo de skills é informado");
                    connectors = found.clone();
                }
            })
            .await;
        assert!(matches!(end, TurnEnd::Done { .. }), "turno falhou: {end:?}");
        assert_eq!(connectors, [("arquivos".to_owned(), "connected".to_owned())]);
    }

    /// Sessão de agente em uma pasta temporária: a edição só acontece conforme a resposta ao pedido.
    async fn edit_note(allow: bool) -> (String, Vec<TurnEvent>) {
        let dir = std::env::temp_dir().join(format!("lume-agent-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("nota.txt"), "conteudo original\n").unwrap();
        let mut req = request("Edite o arquivo nota.txt trocando 'original' por 'novo'. Seja breve.", None);
        req.cwd = dir.to_string_lossy().into_owned();
        req.tools = "default".into();
        req.interactive = true;

        let (mut control, _handle) = TurnControl::new();
        let answer = control.answer.clone();
        let mut events = vec![];
        let end = engine()
            .run_turn(&req, &mut control, &mut |e| {
                if let TurnEvent::Permission { request_id, .. } = e {
                    let _ = answer.send(PermissionDecision::new(request_id, allow));
                }
                events.push(e.clone());
            })
            .await;
        assert!(matches!(end, TurnEnd::Done { .. }), "turno falhou: {end:?}");
        let content = std::fs::read_to_string(dir.join("nota.txt")).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        (content, events)
    }

    #[tokio::test]
    #[ignore = "consome uso da conta real"]
    async fn real_cli_edits_file_only_after_approval() {
        let (content, events) = edit_note(true).await;
        assert_eq!(content.trim(), "conteudo novo");
        assert!(events.iter().any(|e| matches!(e, TurnEvent::Permission { tool, .. } if tool == "Edit")));
        assert!(events.iter().any(|e| matches!(e, TurnEvent::ToolCall { name, .. } if name == "Edit")));
        assert!(events.iter().any(|e| matches!(e, TurnEvent::ToolResult { is_error: false, .. })));
    }

    #[tokio::test]
    #[ignore = "consome uso da conta real"]
    async fn real_cli_leaves_file_untouched_when_denied() {
        let (content, events) = edit_note(false).await;
        assert_eq!(content.trim(), "conteudo original");
        assert!(events.iter().any(|e| matches!(e, TurnEvent::Permission { .. })));
    }
}
