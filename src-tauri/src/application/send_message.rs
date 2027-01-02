//! Caso de uso central: enviar uma mensagem e, se a conta atingir o limite,
//! continuar a mesma conversa na próxima conta disponível.

use super::{
    conversations::NEW_CONVERSATION_TITLE,
    flags,
    parked::{Parked, ParkedTurns},
    projects::NEW_SESSION_TITLE,
    ports::{
        AccountRepository, ChatEngine, Clock, ConnectorRepository, ConversationRepository, EventSink, FileLoader,
        Settings, SkillRepository, SwitchLog, VersionControl,
    },
    stall::{resume_prompt, Watch, MAX_STALLS},
    turn_setup::{PrepareTurn, LANGUAGE_GUIDE},
    AppError, AppResult, ChatEvent, PendingUsers, TurnControl,
};
use crate::domain::permission::{needs_you, AUTO_APPROVE_PREFIX};
use crate::domain::{
    account::{earliest_reset, pick_next, Account, Provider},
    workspace::context_percent,
    chat::{
        tool_message, Attachment, APP_NOTE_CLOSE, APP_NOTE_OPEN, Conversation, Injection, PermissionDecision, SubagentStep, TokenUsage, TurnEnd, TurnEvent, TurnRequest, ROLE_ASSISTANT, ROLE_NOTICE,
        ROLE_TOOL, ROLE_USER, ARTIFACT_TOOL, TOOL_EXIT_PLAN, artifact_reads_only,
    },
    team::{without_verdict, Member, MemberConfig},
};
use std::{collections::{HashMap, HashSet}, sync::Arc};
use tokio::sync::mpsc;

const TITLE_MAX_CHARS: usize = 48;
/// Usado quando o provedor não informa o horário do reset.
pub(crate) const DEFAULT_LIMIT_SECONDS: i64 = 3600;
/// Configurações com o resumo das instruções e dos arquivos de conhecimento que a sessão já conhece.
/// Pedido à conta que assume um trabalho começado por outra, na mesma sessão.
const CONTINUE_PROMPT: &str = "A conta anterior atingiu o limite no meio do trabalho. Continue exatamente de onde parou, sem refazer o que já foi feito; confira o estado atual dos arquivos antes de seguir.";
/// Pedido à conta que assume quando a anterior parou com a resposta já entregue, mas os agentes
/// em segundo plano ainda trabalhando.
const CONTINUE_BACKGROUND_PROMPT: &str = "A conta anterior atingiu o limite antes de os agentes em segundo plano terminarem. Retome o trabalho que eles faziam de onde parou, sem refazer o que já foi feito; confira o estado atual dos arquivos antes de seguir.";
/// Depois desse tempo parada, a sessão já saiu do cache do modelo: retomá-la reprocessa o contexto inteiro.
const STALE_SESSION_SECONDS: i64 = 3600;
/// Sessão parada que ocupa ao menos esta parte do contexto não é retomada: uma sessão nova com o
/// diálogo gravado custa uma fração disso.
const STALE_SESSION_CONTEXT_PERCENT: i64 = 30;
/// Aviso gravado quando a conversa parada recomeça numa sessão nova.
const STALE_SESSION_NOTICE: &str = "A conversa estava parada há mais de uma hora com o contexto grande: para não reprocessar tudo, o Lume abriu uma sessão nova com o diálogo até aqui. O agente pode precisar reler arquivos.";
const RULES_PREFIX: &str = "rules_sent:";
const KNOWLEDGE_PREFIX: &str = "knowledge_sent:";
/// Pareceres do time do chat que a sessão da conversa ainda não conhece: vão com a próxima mensagem.
pub(super) const TEAM_REPORTS_PREFIX: &str = "team_reports:";

pub struct SendMessage {
    pub accounts: Arc<dyn AccountRepository>,
    pub conversations: Arc<dyn ConversationRepository>,
    pub switches: Arc<dyn SwitchLog>,
    pub settings: Arc<dyn Settings>,
    pub engine: Arc<dyn ChatEngine>,
    pub prepare: PrepareTurn,
    pub skills: Arc<dyn SkillRepository>,
    pub connectors: Arc<dyn ConnectorRepository>,
    pub files: Arc<dyn FileLoader>,
    pub events: Arc<dyn EventSink>,
    pub clock: Arc<dyn Clock>,
    /// O time do chat vê pelo git o que mudou na pasta.
    pub vcs: Arc<dyn VersionControl>,
    /// Turnos parados no limite de todas as contas, para continuar quando uma voltar.
    pub parked: Arc<ParkedTurns>,
}

/// Aviso gravado na conversa quando o app retoma sozinho um turno que parou no limite.
const RESUMED_NOTICE: &str = "Uma conta voltou: o Lume continuou o pedido que tinha parado no limite.";

/// A etapa de um bot do time do chat dentro do turno.
pub(super) struct TeamStep {
    pub member: Member,
    pub config: MemberConfig,
    /// O que o bot recebe; a mensagem gravada na conversa continua sendo a do usuário.
    pub prompt: String,
    /// Esta etapa entrega a mensagem do usuário; nas seguintes, a sessão já a tem.
    pub first: bool,
}

/// Como acabou um turno (ou a etapa de um bot do time).
#[derive(Debug, PartialEq)]
pub(super) enum Ended {
    /// Resposta completa. Quem chamou avisa a interface: pode haver outra etapa.
    Done(String),
    /// O usuário aprovou o plano do Planejador.
    PlanApproved,
    /// Espera uma conta voltar; o app retoma daqui.
    Parked,
    /// Acabou sem resposta (erro, cancelado); a interface já sabe.
    Stopped,
}

/// O que o turno produziu e ainda não foi gravado na conversa.
#[derive(Default)]
struct Journal {
    /// Texto do assistente desde o último registro.
    segment: String,
    /// Chamadas de ferramenta aguardando resultado: id → (nome, argumentos).
    calls: HashMap<String, (String, String)>,
    /// Algo deste turno já foi gravado.
    recorded: bool,
    /// Chamadas que criaram subagentes neste turno; as demais tarefas (ex.: comandos
    /// em segundo plano) também mandam andamento e fim, que não interessam.
    subagents: HashSet<String>,
    /// Sessão aberta pelo provedor neste turno.
    session: Option<String>,
    /// A resposta já foi entregue e gravada; o processo segue só pelos agentes em segundo plano.
    answered: bool,
    /// Gasto do processo já gravado: o último acumulado que ele informou.
    counted: TokenUsage,
    /// Chamadas ao modelo terminadas depois do último acumulado; viram gasto (sem preço) se o
    /// processo acabar sem informar o acumulado (cancelado, travado, morto).
    uncounted: TokenUsage,
    /// Sessão própria de um bot do time: o contexto dela não é o da conversa.
    own_session: bool,
}

impl Journal {
    /// Texto final a gravar: o trecho em aberto ou, se nada foi transmitido, a resposta inteira.
    fn closing_text(&mut self, full_text: String) -> String {
        let segment = std::mem::take(&mut self.segment);
        if !segment.trim().is_empty() || self.recorded {
            segment
        } else {
            full_text
        }
    }
}

/// Modelo do turno no serviço da conta: o da conversa é do Claude; nos outros serviços
/// vale o escolhido para a conversa ou, sem escolha, o padrão do CLI (texto vazio).
fn model_for(provider: Provider, claude_model: &str, others: &std::collections::BTreeMap<String, String>) -> String {
    match provider {
        Provider::Claude => claude_model.to_owned(),
        other => others.get(other.as_str()).cloned().unwrap_or_default(),
    }
}

/// Por que a conta anterior deixou de atender.
enum Handoff {
    Limit,
    Auth,
    /// Está quase no limite: poupada enquanto outra conta estiver livre.
    NearLimit,
}

impl SendMessage {
    /// `attachment_paths`: arquivos escolhidos pelo usuário; `pasted`: anexos que já
    /// chegaram com conteúdo (ex.: imagens coladas no campo de mensagem).
    pub async fn execute(
        &self,
        conversation_id: &str,
        text: &str,
        attachment_paths: &[String],
        pasted: Vec<Attachment>,
        mut control: TurnControl,
    ) -> AppResult<()> {
        // Escrever de novo é assumir a conversa: o turno parado no limite não volta sozinho depois.
        self.parked.take(conversation_id)?;
        let ended = self.execute_turn(conversation_id, text, attachment_paths, pasted, &mut control, true, None, None).await?;
        self.announce_end(conversation_id, ended);
        Ok(())
    }

    /// Avisa a interface que a resposta está completa (os outros fins já foram avisados).
    pub(super) fn announce_end(&self, conversation_id: &str, ended: Ended) {
        if let Ended::Done(text) = ended {
            self.emit(conversation_id, ChatEvent::Done { text });
        }
    }

    /// Continua o turno que parou com todas as contas no limite, sem gravar a pergunta de novo.
    /// Sem turno parado na conversa, não faz nada.
    pub async fn resume(&self, conversation_id: &str, mut control: TurnControl) -> AppResult<()> {
        let Some(parked) = self.parked.take(conversation_id)? else { return Ok(()) };
        control.unattended = parked.unattended;
        let messages = self.conversations.messages(conversation_id)?;
        // A pergunta que começou o turno; as mandadas no meio dele (também do usuário) vêm depois.
        let asked = match parked.message_id {
            Some(id) => messages.iter().find(|m| m.id == id),
            None => messages.iter().rev().find(|m| m.role == ROLE_USER),
        };
        let Some(asked) = asked else { return Ok(()) };
        // Os anexos guardados com a pergunta; um arquivo que sumiu desde então fica de fora.
        let mut attachments = vec![];
        if let Some(meta) = asked.meta.as_deref().and_then(|m| serde_json::from_str::<serde_json::Value>(m).ok()) {
            for path in meta["paths"].as_array().into_iter().flatten().filter_map(|p| p.as_str()) {
                attachments.extend(self.files.load(path).ok());
            }
            for image in meta["images"].as_array().into_iter().flatten() {
                let field = |k: &str| image[k].as_str().unwrap_or_default().to_owned();
                attachments.push(Attachment { name: field("name"), kind: crate::domain::chat::AttachmentKind::Image, media_type: field("media_type"), data: field("data") });
            }
        }
        self.emit(conversation_id, ChatEvent::Resumed);
        self.conversations.add_message(conversation_id, ROLE_NOTICE, RESUMED_NOTICE, None, None)?;
        self.emit(conversation_id, ChatEvent::Notice { text: RESUMED_NOTICE.into() });
        let text = asked.content.clone();
        if let Some(progress) = self.team_progress(conversation_id) {
            return self.run_team(conversation_id, progress, &text, &[], attachments, Some((parked.continuing, Some(asked.id))), control).await;
        }
        let ended = self.execute_turn(conversation_id, &text, &[], attachments, &mut control, true, Some((parked.continuing, Some(asked.id))), None).await?;
        self.announce_end(conversation_id, ended);
        Ok(())
    }

    /// Turno de uma etapa da esteira: as imagens do pedido já ficam guardadas com a execução,
    /// então a mensagem registra só os nomes delas, sem copiar o conteúdo a cada etapa.
    pub async fn execute_stage(&self, conversation_id: &str, text: &str, images: Vec<Attachment>, mut control: TurnControl) -> AppResult<()> {
        let ended = self.execute_turn(conversation_id, text, &[], images, &mut control, false, None, None).await?;
        self.announce_end(conversation_id, ended);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn execute_turn(
        &self,
        conversation_id: &str,
        text: &str,
        attachment_paths: &[String],
        pasted: Vec<Attachment>,
        control: &mut TurnControl,
        keep_image_data: bool,
        // Retomada de um turno parado no limite (a pergunta já está gravada): se uma conta já tinha
        // trabalhado nele e qual mensagem o começou.
        resuming: Option<(bool, Option<i64>)>,
        // Etapa de um bot do time do chat; sem ela, é um turno comum.
        step: Option<&TeamStep>,
    ) -> AppResult<Ended> {
        let own_session = step.is_some_and(|s| s.member.has_own_session());
        let conversation = self
            .conversations
            .get(conversation_id)?
            .ok_or_else(|| AppError("Conversa não encontrada.".into()))?;
        let loaded = attachment_paths.iter().map(|p| self.files.load(p));
        let mut attachments = match step {
            // A mensagem já foi entregue: um arquivo que sumiu desde então (o próprio time pode tê-lo movido) fica de fora.
            Some(step) if !step.first => loaded.flatten().collect(),
            _ => loaded.collect::<AppResult<Vec<_>>>()?,
        };
        let meta = user_meta(&attachments, attachment_paths, &pasted, keep_image_data);
        attachments.extend(pasted);
        let title = match resuming {
            Some(_) => conversation.title.clone(),
            None => self.store_user_message(&conversation, text, meta.as_deref())?,
        };
        let mut setup = self.prepare.prepare(&conversation, text)?;
        if let Some(step) = step {
            self.announce_member(conversation_id, step.member)?;
            setup.take_step(step.member, &step.config);
        }
        let message = text;
        // O que o bot recebe: no turno comum, a própria mensagem.
        let text = step.map_or(text, |s| s.prompt.as_str());
        let provider_models = conversation.provider_models.clone();
        let context_meta = self.announce_context(conversation_id, &setup.context_titles);
        let messages = self.conversations.messages(conversation_id)?;
        // Quem respondeu por último nesta conversa: poupar uma conta só é novidade se a conta mudou.
        let last_account = messages.iter().rev().find(|m| m.role == ROLE_ASSISTANT).and_then(|m| m.account_id.clone());
        // A pergunta deste turno (na retomada, a que ficou guardada; senão, a que acabou de ser gravada).
        let asked_id = match resuming {
            Some((_, id)) => id,
            None => messages.iter().rev().find(|m| m.role == ROLE_USER).map(|m| m.id),
        };

        let mut tried: Vec<String> = vec![];
        let mut previous: Option<(Account, Handoff)> = None;
        // Sessão em que o turno roda. Se uma conta para no meio do trabalho, a seguinte (do mesmo
        // serviço) continua a sessão dela em vez de refazer o pedido: as transcrições são compartilhadas.
        let mut session = conversation.cli_session_id.clone().filter(|_| !own_session);
        let mut session_provider = conversation.session_provider;
        let mut continuing = resuming.is_some_and(|(c, _)| c);
        // O vigia interrompeu a última tentativa: o que travou, para avisar o agente ao continuar.
        let mut stall_note: Option<String> = None;
        let mut stalls = 0usize;
        // Depois de uma interrupção pelo vigia, a mesma conta continua a sessão (sem escolher de novo).
        let mut retry: Option<Account> = None;
        // A conta da vez não achou a sessão (ex.: um perfil que guarda as próprias sessões): o turno
        // recomeça numa sessão nova, com o diálogo já gravado como contexto.
        let mut session_lost = false;
        // Sessão grande parada além do cache: começa outra com o diálogo, como se tivesse se perdido.
        // A conversa esquece a sessão já: se o turno parar no limite, a retomada não decide de novo.
        // As etapas da esteira ficam de fora: ela decide sozinha quando continuar a sessão de uma etapa.
        let last_activity = messages
            .iter()
            .take_while(|m| Some(m.id) != asked_id)
            .filter(|m| m.role != ROLE_NOTICE)
            .last()
            .map(|m| m.created_at);
        if keep_image_data
            && step.is_none_or(|s| s.first)
            && !continuing
            && session.is_some()
            && conversation.context_percent.unwrap_or(0) >= STALE_SESSION_CONTEXT_PERCENT
            && last_activity.is_some_and(|at| self.clock.now() - at >= STALE_SESSION_SECONDS)
        {
            session = None;
            session_lost = true;
            self.conversations.forget_session(conversation_id)?;
            self.conversations.add_message(conversation_id, ROLE_NOTICE, STALE_SESSION_NOTICE, None, None)?;
            self.emit(conversation_id, ChatEvent::Notice { text: STALE_SESSION_NOTICE.into() });
        }
        // A conta anterior parou com a resposta entregue: a seguinte retoma os agentes em segundo plano.
        let mut background_left = false;
        // Instruções e conhecimento que a sessão já recebeu: cada parte só é reenviada quando muda.
        let standing = [(RULES_PREFIX, setup.rules.as_deref()), (KNOWLEDGE_PREFIX, setup.knowledge_key.as_deref())]
            .map(|(prefix, text)| {
                let key = format!("{prefix}{conversation_id}");
                let print = fingerprint(text);
                let changed = self.settings.text(&key).unwrap_or_default() != print;
                (key, print, changed)
            });
        let reports_key = format!("{TEAM_REPORTS_PREFIX}{conversation_id}");
        let reports = self.settings.text(&reports_key).filter(|r| !r.is_empty());
        let [rules_changed, knowledge_changed] = [standing[0].2, standing[1].2];
        // A sessão gravou a mensagem (e o que foi junto); falhar aqui só faz reenviar.
        let remember_standing = || {
            // A sessão própria de um bot não é a da conversa.
            if own_session {
                return;
            }
            let _ = self.settings.set_text(&reports_key, "");
            for (key, print, _) in &standing {
                let _ = self.settings.set_text(key, print);
            }
        };

        loop {
            let now = self.clock.now();
            let account = match retry.take() {
                Some(account) => account,
                None => {
                    let all = self.accounts.all()?;
                    let spare = self.settings.flag(flags::SWITCH_EARLY, true);
                    let Some(account) = pick_next(&all, now, &tried, spare).cloned() else {
                        let resets_at = earliest_reset(&all, now);
                        let resumes = self.settings.flag(flags::RESUME_ON_RESET, true);
                        if resumes {
                            // O trabalho já feito fica na sessão da conversa: a retomada continua dela.
                            if !own_session && continuing && let Some(id) = &session {
                                self.conversations.update(conversation_id, None, Some(id), None)?;
                                self.conversations.set_session_provider(conversation_id, session_provider)?;
                            }
                            // Só o turno de uma etapa da esteira não guarda o conteúdo das imagens.
                            self.parked.park(conversation_id, Parked { resets_at, continuing: continuing && !own_session, stage: !keep_image_data, message_id: asked_id, unattended: control.unattended })?;
                        }
                        self.emit(conversation_id, ChatEvent::Exhausted { resets_at, resumes });
                        return Ok(if resumes { Ended::Parked } else { Ended::Stopped });
                    };
                    if let Some((from, reason)) = previous.take() {
                        self.announce_switch(conversation_id, &title, &from, &account, reason)?;
                    } else if tried.is_empty() {
                        // Na primeira tentativa, avisa se a conta da vez foi poupada por estar quase no limite.
                        let spared = pick_next(&all, now, &tried, false).filter(|a| a.id != account.id);
                        if let Some(from) = spared.filter(|_| last_account.as_deref() != Some(account.id.as_str())) {
                            self.announce_switch(conversation_id, &title, &from.clone(), &account, Handoff::NearLimit)?;
                        }
                    }
                    tried.push(account.id.clone());
                    account
                }
            };
            self.emit(conversation_id, ChatEvent::Account { id: account.id.clone(), name: account.name.clone() });

            // A sessão só existe no serviço que a criou: uma conta de outro tipo começa
            // uma sessão nova e recebe o diálogo já gravado como contexto.
            // Uma sessão nova já começou depois da perdida: daqui em diante ela é retomada normalmente.
            if session.is_some() {
                session_lost = false;
            }
            let foreign_session = session_lost || (session.is_some() && session_provider != account.provider);
            let extra_system = if foreign_session && !own_session {
                let sections = [setup.extra_system.clone(), self.prepare.dialogue(&conversation)?];
                Some(sections.into_iter().flatten().collect::<Vec<_>>().join("\n\n")).filter(|s| !s.is_empty())
            } else {
                setup.extra_system.clone()
            };
            let resume = session.clone().filter(|_| !foreign_session);
            let carry_on = continuing && resume.is_some();
            // A resposta já foi entregue: sem como continuar a sessão, a pergunta não é refeita nesta conta.
            if background_left && !carry_on {
                let notice = format!("A conta {} não pode continuar a sessão; os agentes em segundo plano não terminaram.", account.name);
                self.conversations.add_message(conversation_id, ROLE_NOTICE, &notice, None, None)?;
                self.emit(conversation_id, ChatEvent::Notice { text: notice });
                return Ok(Ended::Done(String::new()));
            }
            let prompt = match &resume {
                Some(_) if carry_on && stall_note.is_some() => resume_prompt(stall_note.as_deref().unwrap_or_default()),
                Some(_) if carry_on && background_left => CONTINUE_BACKGROUND_PROMPT.to_owned(),
                Some(_) if carry_on => CONTINUE_PROMPT.to_owned(),
                Some(_) if own_session => text.to_owned(),
                Some(_) => resumed_prompt(
                    rules_changed.then(|| setup.rules.as_deref().unwrap_or_default()),
                    knowledge_changed.then(|| setup.knowledge.as_deref().unwrap_or_default()),
                    reports.as_deref(),
                    text,
                ),
                // A sessão que recebeu o pedido não serve aqui, e o diálogo pode vir sem ele: vai de novo.
                None if !own_session && step.is_some_and(|s| !s.first) => format!("{text}\n\n{message}"),
                None => text.to_owned(),
            };
            let request = TurnRequest {
                provider: account.provider,
                config_dir: account.config_dir.clone(),
                cwd: conversation.cwd.clone(),
                model: model_for(account.provider, &setup.model, &provider_models),
                resume,
                prompt,
                // Continuando a sessão, os anexos já estão nela (os que vão só pelo caminho continuam precisando da pasta).
                attachments: if carry_on {
                    vec![]
                } else if step.is_some_and(|s| !s.first) && session.is_some() && !foreign_session {
                    attachments.iter().filter(|a| a.kind == crate::domain::chat::AttachmentKind::Reference).cloned().collect()
                } else {
                    attachments.clone()
                },
                extra_system,
                tools: setup.tools.clone(),
                effort: setup.effort.clone(),
                permission_mode: setup.permission_mode.clone(),
                interactive: setup.interactive,
                artifacts: setup.artifacts,
                design: setup.design,
                account_connectors: setup.account_connectors,
                background_tasks: setup.background_tasks,
                // No Codex, que não pede autorização, quem só lê roda como a conversa comum: sem escrever.
                chat: !conversation.is_agent() || step.is_some_and(|s| s.member.only_reads()),
                denied_skills: setup.denied_skills.clone(),
                denied_tools: setup.denied_tools.clone(),
                mcp_config: setup.mcp_config.clone(),
                allowed_tools: setup.allowed_tools.clone(),
                read_dirs: setup.read_dirs.clone(),
                mcp_servers: setup.mcp_servers.clone(),
            };
            stall_note = None;
            let mut journal = Journal { own_session, ..Default::default() };
            // As suas respostas passam pelo vigia a caminho do motor: ele sabe quando você respondeu.
            // As aprovações do próprio app vão direto.
            let (relay, relayed) = mpsc::unbounded_channel();
            let mut yours = std::mem::replace(&mut control.decisions, relayed);
            let answer = relay.clone();
            let pending_users = control.pending_users.clone();
            let open_requests = control.open_requests.clone();
            // O pedido respondido, ou cancelado pelo CLI, não espera mais você.
            let close_request = |id: &str| {
                open_requests.lock().unwrap_or_else(|e| e.into_inner()).retain(|r| !matches!(r, ChatEvent::Permission { request_id, .. } if request_id == id));
            };
            // Vigia: tempo demais sem nenhum evento (um conector que não devolve a chamada, um CLI parado)
            // interrompe o turno; esperar a sua autorização não conta.
            let watch = std::sync::Mutex::new(Watch::new(tokio::time::Instant::now(), control.unattended));
            let cancel = control.cancel.clone();
            let mut stalled: Option<String> = None;
            let mut plan_approved = false;
            // Mensagens mandadas agora são para o agente da conversa, não para o bot que só confere:
            // recusadas, esperam a vez na fila.
            let mut refused = own_session.then(|| std::mem::replace(&mut control.injections, mpsc::unbounded_channel().1));
            let end = {
                let mut listen = |event: &TurnEvent| {
                    // Fora da esteira, criar ou alterar um artifact passa por você, a não ser no modo de aceitar
                    // edições (ou sem permissões); as consultas seguem sozinhas.
                    let edits_pass = matches!(setup.permission_mode.as_str(), "acceptEdits" | "bypassPermissions");
                    let approved = matches!(event, TurnEvent::Permission { tool, input, .. }
                        if if setup.design && tool == ARTIFACT_TOOL { edits_pass || artifact_reads_only(input) }
                        else { self.is_tool_allowed(conversation_id, tool) || self.auto_approves(conversation_id, tool, input) });
                    let asks_you = matches!(event, TurnEvent::Permission { .. }) && !approved;
                    if let Ok(mut w) = watch.lock() {
                        w.see(event, asks_you, tokio::time::Instant::now());
                    }
                    // O Planejador para quando você aprova o plano: quem o executa é o Implementador.
                    let hands_over = step.is_some_and(|s| s.member == Member::Planner)
                        && matches!(event, TurnEvent::ToolResult { id, is_error: false, .. } if journal.calls.get(id).is_some_and(|(name, _)| name == TOOL_EXIT_PLAN));
                    match event {
                        TurnEvent::Permission { request_id, .. } if approved => {
                            let _ = answer.send(PermissionDecision::new(request_id, true));
                        }
                        TurnEvent::Permission { request_id, tool, input, description } => {
                            let request = ChatEvent::Permission {
                                request_id: request_id.clone(),
                                tool: tool.clone(),
                                input: input.clone(),
                                description: description.clone(),
                            };
                            // Guardado antes do aviso: uma tela que carrega neste instante o recebe por um dos dois.
                            open_requests.lock().unwrap_or_else(|e| e.into_inner()).push(request.clone());
                            self.emit(conversation_id, request);
                        }
                        TurnEvent::PermissionCancelled(request_id) => {
                            close_request(request_id);
                            self.emit(conversation_id, ChatEvent::PermissionCancelled { request_id: request_id.clone() });
                        }
                        _ => self.forward(conversation_id, &account, &mut journal, &pending_users, event),
                    }
                    if hands_over {
                        plan_approved = true;
                        cancel.notify_one();
                    }
                };
                let turn = self.engine.run_turn(&request, control, &mut listen);
                tokio::pin!(turn);
                loop {
                    // Confere de novo daqui a pouco mesmo com prazo mais longe: um evento novo pode
                    // encurtá-lo (ex.: uma chamada de conector que começou).
                    let poll = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
                    let wake = watch.lock().ok().and_then(|w| w.deadline()).map_or(poll, |d| d.min(poll));
                    tokio::select! {
                        end = &mut turn => break end,
                        Some(decision) = yours.recv() => {
                            close_request(&decision.request_id);
                            if let Ok(mut w) = watch.lock() {
                                w.answered(&decision.request_id, tokio::time::Instant::now());
                            }
                            let _ = relay.send(decision);
                        }
                        _ = tokio::time::sleep_until(wake), if stalled.is_none() => {
                            if let Ok(w) = watch.lock()
                                && w.deadline().is_some_and(|d| d <= tokio::time::Instant::now())
                            {
                                stalled = Some(w.culprit());
                                cancel.notify_one();
                            }
                        }
                        Some((_, ack)) = async { refused.as_mut()?.recv().await }, if own_session => {
                            let _ = ack.send(false);
                        }
                    }
                }
            };
            if let Some(injections) = refused {
                control.injections = injections;
            }
            control.decisions = yours;
            // O processo que esperava as respostas acabou.
            control.open_requests.lock().unwrap_or_else(|e| e.into_inner()).clear();
            // O processo acabou sem informar o gasto das últimas chamadas: grava o que elas somaram, sem preço.
            if journal.uncounted.total() > 0 {
                let _ = self.conversations.add_usage(conversation_id, Some(&account.id), &journal.uncounted);
            }

            if plan_approved {
                // O motor pode ter acabado sozinho antes do aviso: ele não pode cancelar a próxima etapa.
                let _ = tokio::time::timeout(std::time::Duration::ZERO, cancel.notified()).await;
                self.record_segment(conversation_id, &account.id, &mut journal);
                self.record_unanswered_calls(conversation_id, &account.id, &mut journal);
                remember_standing();
                if let Some(id) = journal.session.as_deref().or(session.as_deref()) {
                    self.conversations.update(conversation_id, None, Some(id), None)?;
                    self.conversations.set_session_provider(conversation_id, account.provider)?;
                }
                return Ok(Ended::PlanApproved);
            }

            // Interrompido pelo vigia: grava o que veio, avisa e continua a mesma sessão na mesma conta.
            if let (Some(culprit), TurnEnd::Cancelled) = (stalled, &end) {
                self.record_segment(conversation_id, &account.id, &mut journal);
                self.record_unanswered_calls(conversation_id, &account.id, &mut journal);
                stalls += 1;
                if stalls > MAX_STALLS {
                    let message = format!("{culprit}. O agente travou {stalls} vezes seguidas e o turno foi encerrado.");
                    self.conversations.add_message(conversation_id, ROLE_NOTICE, &message, None, None)?;
                    return Err(AppError(message));
                }
                let notice = format!("{culprit}: o app interrompeu a chamada e o agente segue sem ela.");
                self.conversations.add_message(conversation_id, ROLE_NOTICE, &notice, None, None)?;
                self.emit(conversation_id, ChatEvent::Notice { text: notice });
                self.emit(conversation_id, ChatEvent::Reset);
                remember_standing();
                keep_session(&journal, &account, &mut session, &mut session_provider, &mut continuing);
                stall_note = Some(culprit);
                retry = Some(account);
                continue;
            }

            // Com a resposta já entregue, um limite ou login vencido no fim (enquanto os agentes em segundo
            // plano trabalhavam) passa para a conta seguinte, que retoma os agentes na mesma sessão.
            let cut = journal.answered && matches!(end, TurnEnd::Limited { .. } | TurnEnd::AuthError(_));
            background_left |= cut;
            if cut {
                remember_standing();
                self.record_segment(conversation_id, &account.id, &mut journal);
            }
            match end {
                TurnEnd::Done { session_id, text } => {
                    self.record_unanswered_calls(conversation_id, &account.id, &mut journal);
                    let text = journal.closing_text(text);
                    let shown = if step.is_some_and(|s| s.member.gives_verdict()) { without_verdict(&text) } else { text.clone() };
                    if !shown.trim().is_empty() {
                        self.conversations.add_message(
                            conversation_id,
                            ROLE_ASSISTANT,
                            &shown,
                            Some(&account.id),
                            context_meta.as_deref(),
                        )?;
                    }
                    if !own_session {
                        self.conversations.update(conversation_id, None, session_id.as_deref(), None)?;
                        remember_standing();
                        if session_id.is_some() {
                            self.conversations.set_session_provider(conversation_id, account.provider)?;
                        }
                    }
                    return Ok(Ended::Done(text));
                }
                TurnEnd::Limited { resets_at } => {
                    let until = resets_at.unwrap_or(now + DEFAULT_LIMIT_SECONDS);
                    self.accounts.set_limited(&account.id, Some(until))?;
                    self.events.accounts_changed();
                    self.emit(conversation_id, ChatEvent::Reset);
                    if !self.settings.flag(flags::AUTO_SWITCH, true) && background_left {
                        // A resposta já foi entregue: termina com um aviso, não com erro.
                        let notice = format!("A conta {} atingiu o limite antes de os agentes em segundo plano terminarem.", account.name);
                        self.conversations.add_message(conversation_id, ROLE_NOTICE, &notice, None, None)?;
                        self.emit(conversation_id, ChatEvent::Notice { text: notice });
                        return Ok(Ended::Done(String::new()));
                    }
                    if !self.settings.flag(flags::AUTO_SWITCH, true) {
                        let message = format!(
                            "A conta {} atingiu o limite e a troca automática está desligada.",
                            account.name
                        );
                        self.emit(conversation_id, ChatEvent::Error { message });
                        return Ok(Ended::Stopped);
                    }
                    keep_session(&journal, &account, &mut session, &mut session_provider, &mut continuing);
                    previous = Some((account, Handoff::Limit));
                }
                TurnEnd::AuthError(_) => {
                    self.accounts.set_auth(&account.id, false)?;
                    self.events.accounts_changed();
                    self.emit(conversation_id, ChatEvent::Reset);
                    keep_session(&journal, &account, &mut session, &mut session_provider, &mut continuing);
                    previous = Some((account, Handoff::Auth));
                }
                TurnEnd::Failed(message) if request.resume.is_some() && is_missing_session(&message) => {
                    session = None;
                    session_lost = true;
                    continuing = false;
                    self.emit(conversation_id, ChatEvent::Reset);
                    retry = Some(account);
                }
                TurnEnd::Failed(message) => {
                    self.emit(conversation_id, ChatEvent::Error { message });
                    return Ok(Ended::Stopped);
                }
                TurnEnd::Cancelled => {
                    remember_standing();
                    self.record_segment(conversation_id, &account.id, &mut journal);
                    self.emit(conversation_id, ChatEvent::Cancelled);
                    return Ok(Ended::Stopped);
                }
            }
        }
    }

    pub(super) fn emit(&self, conversation_id: &str, event: ChatEvent) {
        self.events.chat(conversation_id, event);
    }

    /// Grava a mensagem do usuário e dá título à conversa na primeira mensagem,
    /// a não ser que ela já tenha um título próprio (ex.: a rodada de uma tarefa agendada).
    fn store_user_message(&self, conversation: &Conversation, text: &str, meta: Option<&str>) -> AppResult<String> {
        let first = self.conversations.message_count(&conversation.id)? == 0;
        self.conversations.add_message(&conversation.id, ROLE_USER, text, None, meta)?;
        let untitled = [NEW_CONVERSATION_TITLE, NEW_SESSION_TITLE].contains(&conversation.title.as_str());
        if !first || !untitled {
            return Ok(conversation.title.clone());
        }
        let title = make_title(text);
        self.conversations.update(&conversation.id, Some(&title), None, None)?;
        self.emit(&conversation.id, ChatEvent::Title { title: title.clone() });
        Ok(title)
    }

    /// Informa quais conversas anteriores entraram como contexto; devolve o registro para a mensagem.
    fn announce_context(&self, conversation_id: &str, titles: &[String]) -> Option<String> {
        if titles.is_empty() {
            return None;
        }
        self.emit(conversation_id, ChatEvent::Context { titles: titles.to_vec() });
        Some(serde_json::json!({ "context": titles }).to_string())
    }

    fn announce_switch(
        &self,
        conversation_id: &str,
        title: &str,
        from: &Account,
        to: &Account,
        reason: Handoff,
    ) -> AppResult<()> {
        self.switches.record(&from.name, &to.name, title)?;
        if !self.settings.flag(flags::NOTIFY_SWITCH, true) {
            return Ok(());
        }
        let text = match reason {
            Handoff::Limit => format!("Limite da conta {} atingido · continuando com {}", from.name, to.name),
            Handoff::Auth => format!("A conta {} precisa de novo login · continuando com {}", from.name, to.name),
            Handoff::NearLimit => format!("A conta {} está quase no limite · usando {}", from.name, to.name),
        };
        self.conversations.add_message(conversation_id, ROLE_NOTICE, &text, None, None)?;
        self.emit(conversation_id, ChatEvent::Notice { text });
        Ok(())
    }

    /// Grava o texto transmitido até aqui como uma mensagem do assistente.
    fn record_segment(&self, conversation_id: &str, account_id: &str, journal: &mut Journal) {
        let segment = std::mem::take(&mut journal.segment);
        if segment.trim().is_empty() {
            return;
        }
        if self.conversations.add_message(conversation_id, ROLE_ASSISTANT, &segment, Some(account_id), None).is_ok() {
            journal.recorded = true;
            self.emit(conversation_id, ChatEvent::Step);
        }
    }

    fn record_tool(&self, conversation_id: &str, account_id: &str, journal: &mut Journal, content: &str) {
        if self.conversations.add_message(conversation_id, ROLE_TOOL, content, Some(account_id), None).is_ok() {
            journal.recorded = true;
            self.emit(conversation_id, ChatEvent::Step);
        }
    }

    /// Chamadas que terminaram sem resultado (ex.: não autorizadas) também ficam na conversa.
    fn record_unanswered_calls(&self, conversation_id: &str, account_id: &str, journal: &mut Journal) {
        for (id, (name, input)) in std::mem::take(&mut journal.calls) {
            self.record_tool(conversation_id, account_id, journal, &tool_message(&id, &name, &input, None, false));
        }
    }

    fn is_tool_allowed(&self, conversation_id: &str, tool: &str) -> bool {
        matches!(self.conversations.get(conversation_id), Ok(Some(c)) if c.allowed_tools.iter().any(|t| t == tool))
    }

    /// Bot da esteira: o app aprova sozinho o que não é crítico; perguntas, planos e ações críticas
    /// continuam chegando a você.
    fn auto_approves(&self, conversation_id: &str, tool: &str, input: &str) -> bool {
        if !self.settings.flag(&format!("{AUTO_APPROVE_PREFIX}{conversation_id}"), false) {
            return false;
        }
        matches!(self.conversations.get(conversation_id), Ok(Some(c)) if !needs_you(tool, input, &c.cwd))
    }

    /// Repassa à interface o que acontece durante o turno, grava o uso de
    /// ferramentas na conversa e registra o consumo da conta.
    fn forward(
        &self,
        conversation_id: &str,
        account: &Account,
        journal: &mut Journal,
        pending_users: &PendingUsers,
        event: &TurnEvent,
    ) {
        let account_id = account.id.as_str();
        match event {
            TurnEvent::Delta(text) => {
                journal.segment.push_str(text);
                self.emit(conversation_id, ChatEvent::Delta { text: text.clone() });
            }
            TurnEvent::ToolCall { id, name, input } => {
                self.record_segment(conversation_id, account_id, journal);
                journal.calls.insert(id.clone(), (name.clone(), input.clone()));
                self.emit(conversation_id, ChatEvent::ToolStart { id: id.clone(), name: name.clone(), input: input.clone() });
            }
            TurnEvent::ToolResult { id, output, is_error } => {
                if let Some((name, input)) = journal.calls.remove(id) {
                    let content = tool_message(id, &name, &input, Some(output), *is_error);
                    self.record_tool(conversation_id, account_id, journal, &content);
                }
            }
            // Os pedidos de autorização são tratados antes de chegar aqui (ver `execute_turn`).
            TurnEvent::Permission { .. } | TurnEvent::PermissionCancelled(_) => {}
            TurnEvent::Thinking(text) => self.emit(conversation_id, ChatEvent::Thinking { text: text.clone() }),
            TurnEvent::SubagentDelta(text) => self.emit(conversation_id, ChatEvent::Subagent { text: text.clone() }),
            TurnEvent::Subagent { parent, step } => {
                let lifecycle = matches!(step, SubagentStep::Progress { .. } | SubagentStep::Finished { .. });
                if lifecycle && !journal.subagents.contains(parent) {
                    // Fim de outra tarefa (ex.: comando em segundo plano): a interface tira o aviso dela.
                    if matches!(step, SubagentStep::Finished { .. }) {
                        self.emit(conversation_id, ChatEvent::TaskDone { id: parent.clone() });
                    }
                    return;
                }
                journal.subagents.insert(parent.clone());
                // Saídas longas são encurtadas já aqui: a interface ao vivo e a gravada mostram o mesmo.
                let step = step.truncated();
                // O andamento é passageiro; o resto fica gravado para rever o trabalho depois.
                if !matches!(step, SubagentStep::Progress { .. }) {
                    let _ = self.conversations.add_subagent_step(conversation_id, parent, &step.to_record());
                }
                self.emit(conversation_id, ChatEvent::AgentStep { parent: parent.clone(), step });
            }
            TurnEvent::AwaitingBackground => {
                // A resposta já está completa: vira mensagem (copiável) enquanto os agentes trabalham.
                let text = journal.segment.clone();
                self.record_unanswered_calls(conversation_id, account_id, journal);
                self.record_segment(conversation_id, account_id, journal);
                // A sessão fica guardada já: parar os agentes ou fechar o app não a perde.
                if let Some(session) = journal.session.as_ref().filter(|_| !journal.own_session) {
                    let _ = self.conversations.update(conversation_id, None, Some(session), None);
                    let _ = self.conversations.set_session_provider(conversation_id, account.provider);
                }
                journal.answered = true;
                self.emit(conversation_id, ChatEvent::Waiting { text });
            }
            TurnEvent::Tool(name) => self.emit(conversation_id, ChatEvent::Tool { name: name.clone() }),
            TurnEvent::ToolTask(id, background) => {
                self.emit(conversation_id, ChatEvent::ToolTask { id: id.clone(), background: *background })
            }
            TurnEvent::Rate(rate) => {
                if self.accounts.set_usage(account_id, rate).is_ok() {
                    self.events.accounts_changed();
                }
            }
            TurnEvent::Context { .. } if journal.own_session => {}
            TurnEvent::Context { used_tokens, window_tokens } => {
                if let Some(percent) = context_percent(*used_tokens, *window_tokens) {
                    let _ = self.conversations.set_context_percent(conversation_id, percent);
                }
            }
            // O acumulado do processo cresce a cada resposta dele: grava só a diferença.
            TurnEvent::Spent(total) => {
                if self.conversations.add_usage(conversation_id, Some(account_id), &total.since(&journal.counted)).is_ok() {
                    journal.counted = *total;
                    journal.uncounted = TokenUsage::default();
                }
            }
            TurnEvent::Call(usage) => journal.uncounted.add(usage),
            TurnEvent::Environment { skills, connectors, .. } => {
                let _ = self.skills.remember(skills);
                for (key, status) in connectors {
                    let _ = self.connectors.set_status(key, status);
                }
            }
            TurnEvent::UserRead(id) => {
                let record = pending_users.lock().unwrap_or_else(|e| e.into_inner()).remove(id);
                if let Some((text, meta)) = record {
                    // O que o agente disse até aqui fica antes da mensagem, como na conversa real.
                    self.record_segment(conversation_id, account_id, journal);
                    if self.conversations.add_message(conversation_id, ROLE_USER, &text, None, meta.as_deref()).is_ok() {
                        journal.recorded = true;
                        self.emit(conversation_id, ChatEvent::Injected { id: id.clone() });
                    }
                }
            }
            TurnEvent::Session(id) => journal.session = Some(id.clone()),
            TurnEvent::ApiError(_) | TurnEvent::Result { .. } => {}
        }
    }
}

impl SendMessage {
    /// Monta a mensagem a entregar durante o turno e o registro dos anexos para gravá-la.
    pub fn injection(&self, id: &str, text: &str, attachment_paths: &[String], pasted: Vec<Attachment>) -> AppResult<(Injection, Option<String>)> {
        let mut attachments = attachment_paths.iter().map(|p| self.files.load(p)).collect::<AppResult<Vec<_>>>()?;
        let meta = user_meta(&attachments, attachment_paths, &pasted, true);
        attachments.extend(pasted);
        Ok((Injection { id: id.to_owned(), prompt: text.to_owned(), attachments }, meta))
    }
}

/// Registro dos anexos na mensagem do usuário: nomes para exibir e o necessário
/// para reenviar (caminhos dos arquivos e conteúdo das imagens coladas).
/// `keep_image_data`: guarda o conteúdo das imagens coladas (para as miniaturas da conversa);
/// sem ele, só os nomes.
fn user_meta(files: &[Attachment], paths: &[String], pasted: &[Attachment], keep_image_data: bool) -> Option<String> {
    if files.is_empty() && pasted.is_empty() {
        return None;
    }
    let names: Vec<&str> = files.iter().chain(pasted).map(|a| a.name.as_str()).collect();
    let images: Vec<serde_json::Value> = pasted
        .iter()
        .filter(|_| keep_image_data)
        .map(|a| serde_json::json!({ "name": a.name, "media_type": a.media_type, "data": a.data }))
        .collect();
    Some(serde_json::json!({ "attachments": names, "paths": paths, "images": images }).to_string())
}

/// Uma conta que parou no meio do trabalho (algo já foi gravado) deixa a sessão para a próxima
/// continuar. Sem trabalho feito, a próxima refaz o pedido como antes.
fn keep_session(journal: &Journal, account: &Account, session: &mut Option<String>, provider: &mut Provider, continuing: &mut bool) {
    if let Some(id) = journal.session.clone().filter(|_| journal.recorded) {
        *session = Some(id);
        *provider = account.provider;
        *continuing = true;
    }
}

/// Resumo das instruções em vigor; vazio quando não há nenhuma.
fn fingerprint(standing: Option<&str>) -> String {
    use sha2::{Digest, Sha256};
    match standing.filter(|s| !s.is_empty()) {
        Some(text) => Sha256::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect(),
        None => String::new(),
    }
}

/// Mensagem de uma sessão retomada, com um aviso do aplicativo na frente. O CLI ignora o prompt de
/// sistema ao retomar: o idioma vai sempre, e das instruções e do conhecimento só o que mudou
/// depois que a sessão abriu.
fn resumed_prompt(rules: Option<&str>, knowledge: Option<&str>, reports: Option<&str>, text: &str) -> String {
    let mut note = format!("{LANGUAGE_GUIDE}\n");
    if let Some(rules) = rules {
        let rules = if rules.is_empty() { "Nenhuma instrução de projeto ou de agente está em vigor." } else { rules };
        note.push_str(&format!(
            "As instruções de projeto e de agente desta conversa foram atualizadas; valem a partir desta mensagem \
             e substituem as anteriores:\n{rules}\n"
        ));
    }
    if let Some(knowledge) = knowledge {
        let knowledge = if knowledge.is_empty() { "O projeto não tem mais arquivos de conhecimento." } else { knowledge };
        note.push_str(&format!(
            "Os arquivos de conhecimento do projeto mudaram; esta lista substitui a anterior e o que já foi lido deles \
             pode estar desatualizado:\n{knowledge}\n"
        ));
    }
    if let Some(reports) = reports {
        note.push_str(&format!("{reports}\n"));
    }
    format!("{APP_NOTE_OPEN}\n{note}{APP_NOTE_CLOSE}\n\n{text}")
}

pub fn make_title(text: &str) -> String {
    let line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("Nova conversa").trim();
    if line.chars().count() <= TITLE_MAX_CHARS {
        return line.to_owned();
    }
    let cut: String = line.chars().take(TITLE_MAX_CHARS).collect();
    format!("{}…", cut.trim_end())
}

/// O CLI não achou a sessão a retomar (ela ficou em outro perfil ou foi apagada).
fn is_missing_session(message: &str) -> bool {
    message.contains("No conversation found with session ID")
}

#[cfg(test)]
pub(super) mod tests {

    #[test]
    fn stage_turns_record_only_the_image_names() {
        let image = Attachment { name: "tela.png".into(), kind: crate::domain::chat::AttachmentKind::Image, media_type: "image/png".into(), data: "iVBORw0K".into() };
        let full = user_meta(&[], &[], std::slice::from_ref(&image), true).unwrap();
        let names_only = user_meta(&[], &[], &[image], false).unwrap();
        assert!(full.contains("iVBORw0K"));
        assert!(!names_only.contains("iVBORw0K") && names_only.contains("tela.png"));
    }

    #[test]
    fn each_service_gets_its_own_model() {
        let others = std::collections::BTreeMap::from([("gemini".to_owned(), "gemini-pro".to_owned())]);
        assert_eq!(model_for(Provider::Claude, "opus", &others), "opus");
        assert_eq!(model_for(Provider::Gemini, "opus", &others), "gemini-pro");
        assert_eq!(model_for(Provider::ChatGpt, "opus", &others), "", "sem escolha, o Codex usa o modelo dele");
    }

    use super::*;
    use crate::application::fakes::*;
    use crate::domain::{account::{sample, Provider}, chat::{AttachmentKind, RateInfo, TokenUsage, TurnRequest}, history::Snippet};

    pub(in crate::application) fn use_case(world: &World, engine: ScriptedEngine) -> SendMessage {
        SendMessage {
            accounts: world.store.clone(),
            conversations: world.store.clone(),
            switches: world.store.clone(),
            settings: world.store.clone(),
            engine: Arc::new(engine),
            prepare: PrepareTurn {
                settings: world.store.clone(),
                history: world.history.clone(),
                skills: world.skills.clone(),
                agents: world.store.clone(),
                projects: world.store.clone(),
                connectors: world.store.clone(),
                conversations: world.store.clone(),
                knowledge: world.knowledge.clone(),
            },
            skills: world.skills.clone(),
            connectors: world.store.clone(),
            events: world.events.clone(),
            files: Arc::new(FakeFiles(vec![Attachment::text("nota.md", "conteúdo")])),
            clock: Arc::new(FixedClock(1000)),
            vcs: Arc::new(FakeVcs::default()),
            parked: Arc::new(ParkedTurns::new(world.store.clone())),
        }
    }

    #[tokio::test]
    async fn next_account_continues_the_session_when_work_was_done() {
        let world = World::with_accounts(vec![sample("pessoal", 1), sample("trabalho", 2)]);
        let engine = ScriptedEngine::new(|req, call| match call {
            1 => {
                assert_eq!((req.resume.as_deref(), req.prompt.as_str()), (None, "olá"));
                let work = vec![
                    TurnEvent::Session("s1".into()),
                    TurnEvent::ToolCall { id: "t1".into(), name: "Edit".into(), input: "{}".into() },
                    TurnEvent::ToolResult { id: "t1".into(), output: "ok".into(), is_error: false },
                ];
                (work, TurnEnd::Limited { resets_at: Some(5000) })
            }
            _ => {
                assert_eq!(req.resume.as_deref(), Some("s1"), "a conta seguinte continua a mesma sessão");
                assert_eq!(req.prompt, CONTINUE_PROMPT, "sem refazer o pedido");
                assert!(req.attachments.is_empty());
                (vec![], TurnEnd::Done { session_id: Some("s1".into()), text: "pronto".into() })
            }
        });
        use_case(&world, engine).execute("c1", "olá", &[], vec![], TurnControl::new().0).await.unwrap();
        let messages = world.store.messages("c1").unwrap();
        let roles: Vec<&str> = messages.iter().map(|m| m.role.as_str()).collect();
        assert_eq!(roles, ["user", "tool", "notice", "assistant"]);
        assert_eq!(messages[3].account_id.as_deref(), Some("trabalho"));
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_connector_is_interrupted_and_the_session_continues() {
        let world = World::with_accounts(vec![sample("pessoal", 1)]);
        let engine = ScriptedEngine::new(|req, call| match call {
            1 => {
                let work = vec![
                    TurnEvent::Session("s1".into()),
                    TurnEvent::ToolCall { id: "t1".into(), name: "mcp__claude_ai_Atlassian__getJiraIssue".into(), input: "{}".into() },
                ];
                (work, TurnEnd::Done { session_id: None, text: String::new() })
            }
            _ => {
                assert_eq!(req.resume.as_deref(), Some("s1"), "segue na mesma sessão");
                assert!(req.prompt.starts_with("O conector Atlassian (getJiraIssue) não respondeu em 3 minutos"), "{}", req.prompt);
                (vec![], TurnEnd::Done { session_id: Some("s1".into()), text: "segui sem ele".into() })
            }
        });
        engine.hangs.lock().unwrap().push(1);
        use_case(&world, engine).execute("c1", "olá", &[], vec![], TurnControl::new().0).await.unwrap();
        let messages = world.store.messages("c1").unwrap();
        let roles: Vec<&str> = messages.iter().map(|m| m.role.as_str()).collect();
        assert_eq!(roles, ["user", "tool", "notice", "assistant"]);
        assert!(messages[2].content.contains("o app interrompeu a chamada"));
    }

    #[tokio::test(start_paused = true)]
    async fn gives_up_with_an_error_when_it_keeps_stalling() {
        let world = World::with_accounts(vec![sample("pessoal", 1)]);
        let engine = ScriptedEngine::new(|_, _| (vec![TurnEvent::Session("s1".into())], TurnEnd::Done { session_id: None, text: String::new() }));
        engine.hangs.lock().unwrap().extend([1, 2, 3]);
        let err = use_case(&world, engine).execute("c1", "olá", &[], vec![], TurnControl::new().0).await.unwrap_err();
        assert!(err.0.contains("travou 3 vezes"), "{}", err.0);
    }

    #[tokio::test]
    async fn continues_on_next_account_when_limit_is_reached() {
        let world = World::with_accounts(vec![sample("pessoal", 1), sample("trabalho", 2)]);
        let engine = ScriptedEngine::new(|req, account_calls| match account_calls {
            1 => (vec![TurnEvent::Delta("parcial".into())], TurnEnd::Limited { resets_at: Some(5000) }),
            _ => {
                assert_eq!(req.prompt, "olá", "a mesma mensagem é reenviada");
                (vec![TurnEvent::Delta("resposta".into())], TurnEnd::Done { session_id: Some("s1".into()), text: "resposta".into() })
            }
        });
        use_case(&world, engine).execute("c1", "olá", &[], vec![], TurnControl::new().0).await.unwrap();

        let accounts = world.store.all().unwrap();
        assert_eq!(accounts[0].limited_until, Some(5000));
        assert_eq!(accounts[1].limited_until, None);

        let messages = world.store.messages("c1").unwrap();
        let roles: Vec<&str> = messages.iter().map(|m| m.role.as_str()).collect();
        assert_eq!(roles, ["user", "notice", "assistant"]);
        assert_eq!(messages[1].content, "Limite da conta pessoal atingido · continuando com trabalho");
        assert_eq!(messages[2].content, "resposta");
        assert_eq!(messages[2].account_id.as_deref(), Some("trabalho"));

        assert_eq!(world.store.recent().unwrap().len(), 1);
        assert_eq!(world.conversation("c1").cli_session_id.as_deref(), Some("s1"));

        let events = world.events.chat_events();
        assert!(events.contains(&ChatEvent::Reset), "o texto parcial é descartado");
        assert_eq!(events.last(), Some(&ChatEvent::Done { text: "resposta".into() }));
    }

    #[tokio::test]
    async fn message_read_mid_turn_is_recorded_between_the_answers() {
        let world = World::with_accounts(vec![sample("pessoal", 1)]);
        let engine = ScriptedEngine::new(|_, _| {
            let events = vec![
                TurnEvent::Delta("Vou começar.".into()),
                TurnEvent::UserRead("primeira".into()),
                TurnEvent::UserRead("desconhecida".into()),
                TurnEvent::Delta("Feito, com BANANA.".into()),
            ];
            (events, TurnEnd::Done { session_id: None, text: "Vou começar.Feito, com BANANA.".into() })
        });
        let control = TurnControl::new().0;
        control.pending_users.lock().unwrap().insert("primeira".into(), ("diga BANANA".into(), None));
        use_case(&world, engine).execute("c1", "olá", &[], vec![], control).await.unwrap();

        let messages = world.store.messages("c1").unwrap();
        let shown: Vec<(&str, &str)> = messages.iter().map(|m| (m.role.as_str(), m.content.as_str())).collect();
        assert_eq!(shown, [("user", "olá"), ("assistant", "Vou começar."), ("user", "diga BANANA"), ("assistant", "Feito, com BANANA.")]);
        assert!(world.events.chat_events().contains(&ChatEvent::Injected { id: "primeira".into() }));
    }

    #[tokio::test]
    async fn background_command_is_announced_until_it_finishes() {
        let world = World::with_accounts(vec![sample("pessoal", 1)]);
        let engine = ScriptedEngine::new(|_, _| {
            let finished = SubagentStep::Finished { status: "completed".into(), summary: String::new() };
            let events = vec![
                TurnEvent::ToolTask("b1".into(), true),
                TurnEvent::Subagent { parent: "b1".into(), step: SubagentStep::Progress { description: "x".into() } },
                TurnEvent::Subagent { parent: "b1".into(), step: finished },
            ];
            (events, TurnEnd::Done { session_id: None, text: "ok".into() })
        });
        use_case(&world, engine).execute("c1", "olá", &[], vec![], TurnControl::new().0).await.unwrap();

        let events = world.events.chat_events();
        assert!(events.contains(&ChatEvent::ToolTask { id: "b1".into(), background: true }));
        assert_eq!(events.iter().filter(|e| matches!(e, ChatEvent::TaskDone { .. })).count(), 1, "só o fim vira aviso");
        assert!(events.contains(&ChatEvent::TaskDone { id: "b1".into() }));
    }

    #[tokio::test]
    async fn background_agents_cut_by_the_limit_continue_on_the_next_account() {
        let world = World::with_accounts(vec![sample("pessoal", 1), sample("trabalho", 2)]);
        let engine = ScriptedEngine::new(|req, call| match call {
            1 => {
                let events = vec![
                    TurnEvent::Session("s1".into()),
                    TurnEvent::Delta("Agente lançado.".into()),
                    TurnEvent::AwaitingBackground,
                ];
                (events, TurnEnd::Limited { resets_at: Some(5000) })
            }
            _ => {
                assert_eq!(req.resume.as_deref(), Some("s1"), "a conta seguinte continua a mesma sessão");
                assert_eq!(req.prompt, CONTINUE_BACKGROUND_PROMPT, "retoma os agentes sem refazer a pergunta");
                (vec![TurnEvent::Delta("Agentes concluídos.".into())], TurnEnd::Done { session_id: Some("s1".into()), text: "Agentes concluídos.".into() })
            }
        });
        use_case(&world, engine).execute("c1", "olá", &[], vec![], TurnControl::new().0).await.unwrap();

        let messages = world.store.messages("c1").unwrap();
        let shown: Vec<(&str, &str)> = messages.iter().map(|m| (m.role.as_str(), m.content.as_str())).collect();
        assert_eq!(shown[..2], [("user", "olá"), ("assistant", "Agente lançado.")], "a resposta já entregue fica");
        assert_eq!(shown[2].0, "notice");
        assert_eq!(shown[3], ("assistant", "Agentes concluídos."));
        assert_eq!(messages[3].account_id.as_deref(), Some("trabalho"));
        assert_eq!(world.store.all().unwrap()[0].limited_until, Some(5000));
        assert!(world.events.chat_events().contains(&ChatEvent::Waiting { text: "Agente lançado.".into() }));
    }

    #[tokio::test]
    async fn account_of_another_service_starts_its_own_session_with_the_dialogue() {
        let mut gpt = sample("gpt", 2);
        gpt.provider = Provider::ChatGpt;
        let world = World::with_accounts(vec![sample("claude", 1), gpt]);
        let spent = |input, cost_usd| TurnEvent::Spent(TokenUsage { input, cost_usd, ..Default::default() });
        let engine = ScriptedEngine::new(move |req, call| match call {
            1 => {
                assert_eq!((req.provider, req.resume.as_deref()), (Provider::Claude, None));
                (vec![spent(100, Some(0.5))], TurnEnd::Done { session_id: Some("sessao-claude".into()), text: "o número é 417".into() })
            }
            2 => {
                assert_eq!(req.resume.as_deref(), Some("sessao-claude"), "o mesmo serviço retoma a sessão");
                (vec![spent(10, Some(0.25))], TurnEnd::Limited { resets_at: Some(5000) })
            }
            _ => {
                assert_eq!(req.provider, Provider::ChatGpt);
                assert_eq!(req.resume, None, "a sessão do Claude não existe no Codex");
                assert!(req.extra_system.as_deref().unwrap().contains("417"), "o diálogo anterior vai como contexto");
                (vec![spent(1, None)], TurnEnd::Done { session_id: Some("sessao-codex".into()), text: "417".into() })
            }
        });
        let uc = use_case(&world, engine);
        uc.execute("c1", "guarde 417", &[], vec![], TurnControl::new().0).await.unwrap();
        assert_eq!(world.conversation("c1").session_provider, Provider::Claude);
        uc.execute("c1", "qual era?", &[], vec![], TurnControl::new().0).await.unwrap();

        let conversation = world.conversation("c1");
        assert_eq!(conversation.cli_session_id.as_deref(), Some("sessao-codex"));
        assert_eq!(conversation.session_provider, Provider::ChatGpt, "a próxima mensagem retoma a sessão do Codex");
        let usage = ConversationRepository::usage(&*world.store, "c1").unwrap();
        assert_eq!((usage.input, usage.cost_usd), (111, Some(0.75)), "os turnos e as tentativas que pararam no limite somam");
    }

    #[tokio::test]
    async fn a_session_the_account_cannot_find_restarts_with_the_dialogue() {
        let world = World::with_accounts(vec![sample("a", 1)]);
        let engine = ScriptedEngine::new(move |req, call| match call {
            1 => (vec![], TurnEnd::Done { session_id: Some("s1".into()), text: "o número é 417".into() }),
            2 => {
                assert_eq!(req.resume.as_deref(), Some("s1"));
                (vec![], TurnEnd::Failed("No conversation found with session ID: s1".into()))
            }
            _ => {
                assert_eq!(req.resume, None, "a sessão perdida não é retomada de novo");
                assert!(req.extra_system.as_deref().unwrap().contains("417"), "o diálogo anterior vai como contexto");
                (vec![], TurnEnd::Done { session_id: Some("s2".into()), text: "417".into() })
            }
        });
        let uc = use_case(&world, engine);
        uc.execute("c1", "guarde 417", &[], vec![], TurnControl::new().0).await.unwrap();
        uc.execute("c1", "qual era?", &[], vec![], TurnControl::new().0).await.unwrap();
        assert_eq!(world.conversation("c1").cli_session_id.as_deref(), Some("s2"), "a próxima mensagem retoma a sessão nova");
    }

    #[tokio::test]
    async fn a_large_session_idle_past_the_cache_restarts_with_the_dialogue() {
        let world = World::with_accounts(vec![sample("a", 1)]);
        let engine = ScriptedEngine::new(move |req, call| match call {
            1 => (vec![], TurnEnd::Done { session_id: Some("s1".into()), text: "o número é 417".into() }),
            2 => {
                assert_eq!(req.resume.as_deref(), Some("s1"), "pouco tempo depois, a sessão é retomada");
                (vec![], TurnEnd::Done { session_id: Some("s1".into()), text: "417".into() })
            }
            _ => {
                assert_eq!(req.resume, None, "a sessão parada não é retomada");
                let dialogue = req.extra_system.as_deref().unwrap();
                assert!(dialogue.contains("417") && !dialogue.contains("e agora?"), "o diálogo anterior vai como contexto, sem a pergunta nova");
                assert_eq!(req.prompt, "e agora?");
                (vec![], TurnEnd::Done { session_id: Some("s2".into()), text: "417".into() })
            }
        });
        // As mensagens ficam gravadas no instante 1000, o mesmo relógio do caso de uso.
        let mut uc = use_case(&world, engine);
        uc.execute("c1", "guarde 417", &[], vec![], TurnControl::new().0).await.unwrap();
        world.store.set_context_percent("c1", STALE_SESSION_CONTEXT_PERCENT).unwrap();
        uc.execute("c1", "qual era?", &[], vec![], TurnControl::new().0).await.unwrap();
        uc.clock = Arc::new(FixedClock(1000 + STALE_SESSION_SECONDS));
        uc.execute("c1", "e agora?", &[], vec![], TurnControl::new().0).await.unwrap();
        assert_eq!(world.conversation("c1").cli_session_id.as_deref(), Some("s2"), "a próxima mensagem retoma a sessão nova");
        assert!(world.events.chat_events().contains(&ChatEvent::Notice { text: STALE_SESSION_NOTICE.into() }));
    }

    #[tokio::test]
    async fn an_idle_session_dropped_before_the_limit_is_not_dropped_again_on_resume() {
        let world = World::with_accounts(vec![sample("a", 1)]);
        let engine = ScriptedEngine::new(move |req, call| match call {
            1 => (vec![], TurnEnd::Done { session_id: Some("s1".into()), text: "o número é 417".into() }),
            2 => (vec![], TurnEnd::Limited { resets_at: Some(9000) }),
            _ => {
                assert_eq!(req.resume, None, "a sessão parada continua esquecida");
                let dialogue = req.extra_system.as_deref().unwrap();
                assert!(dialogue.contains("417") && !dialogue.contains("e agora?"), "o diálogo anterior vai como contexto");
                (vec![], TurnEnd::Done { session_id: Some("s2".into()), text: "417".into() })
            }
        });
        let mut uc = use_case(&world, engine);
        uc.execute("c1", "guarde 417", &[], vec![], TurnControl::new().0).await.unwrap();
        world.store.set_context_percent("c1", 80).unwrap();
        uc.clock = Arc::new(FixedClock(1000 + STALE_SESSION_SECONDS));
        uc.execute("c1", "e agora?", &[], vec![], TurnControl::new().0).await.unwrap();
        let conversation = world.conversation("c1");
        assert_eq!((conversation.cli_session_id, conversation.context_percent), (None, None), "a sessão grande já foi esquecida");
        world.store.set_limited("a", None).unwrap();
        uc.resume("c1", TurnControl::new().0).await.unwrap();
        let notices = world.store.messages("c1").unwrap().into_iter().filter(|m| m.content == STALE_SESSION_NOTICE).count();
        assert_eq!(notices, 1, "o aviso não se repete na retomada");
        assert_eq!(world.conversation("c1").cli_session_id.as_deref(), Some("s2"));
    }

    #[tokio::test]
    async fn pipeline_stages_keep_their_idle_session() {
        let world = World::with_accounts(vec![sample("a", 1)]);
        let engine = ScriptedEngine::new(move |req, call| {
            if call == 2 {
                assert_eq!(req.resume.as_deref(), Some("s1"), "a esteira decide sozinha quando continuar a sessão");
            }
            (vec![], TurnEnd::Done { session_id: Some("s1".into()), text: "ok".into() })
        });
        let mut uc = use_case(&world, engine);
        uc.execute_stage("c1", "planeje", vec![], TurnControl::new().0).await.unwrap();
        world.store.set_context_percent("c1", 40).unwrap();
        uc.clock = Arc::new(FixedClock(1000 + STALE_SESSION_SECONDS));
        uc.execute_stage("c1", "implemente", vec![], TurnControl::new().0).await.unwrap();
    }

    #[test]
    fn a_profile_folder_the_cli_created_is_merged_and_linked() {
        use crate::infrastructure::claude_cli::accounts::link_dir;
        let root = std::env::temp_dir().join(format!("lume-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (shared, profile) = (root.join("main/projects"), root.join("perfil/projects"));
        std::fs::create_dir_all(shared.join("p1")).unwrap();
        std::fs::write(shared.join("p1/antiga.jsonl"), "a").unwrap();
        std::fs::create_dir_all(profile.join("p1")).unwrap();
        std::fs::write(profile.join("p1/nova.jsonl"), "b").unwrap();
        link_dir(&shared, &profile);
        assert!(profile.read_link().is_ok(), "a pasta do perfil virou link");
        assert!(shared.join("p1/nova.jsonl").exists() && shared.join("p1/antiga.jsonl").exists(), "nada se perdeu");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn spend_counts_once_per_process_and_survives_a_cancelled_turn() {
        let world = World::with_accounts(vec![sample("a", 1)]);
        let usage = |input, cost_usd| TokenUsage { input, cost_usd, ..Default::default() };
        let engine = ScriptedEngine::new(move |_, call| match call {
            // O processo responde duas vezes (mensagem no fim do turno): cada resultado traz o acumulado.
            1 => (vec![TurnEvent::Call(usage(100, None)), TurnEvent::Spent(usage(100, Some(1.0))), TurnEvent::Call(usage(50, None)), TurnEvent::Spent(usage(150, Some(1.5)))], TurnEnd::Done { session_id: Some("s1".into()), text: "ok".into() }),
            // Cancelado depois de duas chamadas, antes do resultado.
            _ => (vec![TurnEvent::Call(usage(30, None)), TurnEvent::Call(usage(20, None))], TurnEnd::Cancelled),
        });
        let uc = use_case(&world, engine);
        uc.execute("c1", "oi", &[], vec![], TurnControl::new().0).await.unwrap();
        let spent = ConversationRepository::usage(&*world.store, "c1").unwrap();
        assert_eq!((spent.input, spent.cost_usd, spent.unpriced), (150, Some(1.5), false), "o acumulado não soma duas vezes");
        uc.execute("c1", "faça mais", &[], vec![], TurnControl::new().0).await.unwrap();
        let spent = ConversationRepository::usage(&*world.store, "c1").unwrap();
        assert_eq!((spent.input, spent.cost_usd, spent.unpriced), (200, Some(1.5), true), "o cancelado conta as chamadas, sem preço");
    }

    #[tokio::test]
    async fn reports_earliest_reset_when_every_account_is_limited() {
        let world = World::with_accounts(vec![sample("a", 1), sample("b", 2)]);
        let engine = ScriptedEngine::new(|_, n| (vec![], TurnEnd::Limited { resets_at: Some(2000 + n as i64) }));
        use_case(&world, engine).execute("c1", "olá", &[], vec![], TurnControl::new().0).await.unwrap();
        assert_eq!(world.events.chat_events().last(), Some(&ChatEvent::Exhausted { resets_at: Some(2001), resumes: true }));
    }

    #[tokio::test]
    async fn turn_stopped_at_the_limit_resumes_without_asking_again() {
        let world = World::with_accounts(vec![sample("a", 1), sample("b", 2)]);
        let engine = ScriptedEngine::new(|req, n| match n {
            1 | 2 => (vec![], TurnEnd::Limited { resets_at: Some(2000) }),
            _ => {
                assert_eq!((req.resume.as_deref(), req.prompt.as_str()), (None, "olá"), "nada foi feito: o pedido vai de novo");
                (vec![], TurnEnd::Done { session_id: Some("s1".into()), text: "pronto".into() })
            }
        });
        let uc = use_case(&world, engine);
        uc.execute("c1", "olá", &[], vec![], TurnControl::new().0).await.unwrap();
        assert_eq!(uc.parked.get("c1"), Some(Parked { resets_at: Some(2000), continuing: false, stage: false, message_id: Some(1), unattended: false }));
        world.store.set_limited("a", None).unwrap();
        uc.resume("c1", TurnControl::new().0).await.unwrap();
        let roles: Vec<String> = world.store.messages("c1").unwrap().into_iter().map(|m| m.role).collect();
        // A troca de "a" para "b" e a retomada ficam avisadas; a pergunta não é gravada de novo.
        assert_eq!(roles, ["user", "notice", "notice", "assistant"]);
        assert!(uc.parked.all().is_empty());
        assert!(world.events.chat_events().contains(&ChatEvent::Resumed));
    }

    #[tokio::test]
    async fn resume_sends_the_request_that_started_the_turn_not_a_message_sent_mid_turn() {
        let world = World::with_accounts(vec![sample("a", 1)]);
        let engine = ScriptedEngine::new(|req, n| match n {
            1 => (vec![], TurnEnd::Limited { resets_at: Some(2000) }),
            _ => {
                assert_eq!(req.prompt, "faça X", "o pedido original, não o complemento");
                (vec![], TurnEnd::Done { session_id: None, text: "pronto".into() })
            }
        });
        let uc = use_case(&world, engine);
        uc.execute("c1", "faça X", &[], vec![], TurnControl::new().0).await.unwrap();
        // Mandada no meio do turno: fica gravada depois da pergunta.
        world.store.add_message("c1", ROLE_USER, "também Y", None, None).unwrap();
        world.store.set_limited("a", None).unwrap();
        uc.resume("c1", TurnControl::new().0).await.unwrap();
        assert_eq!(world.store.messages("c1").unwrap().last().unwrap().content, "pronto");
    }

    #[tokio::test]
    async fn resumed_turn_continues_the_session_the_last_account_worked_in() {
        let world = World::with_accounts(vec![sample("a", 1)]);
        let engine = ScriptedEngine::new(|req, n| match n {
            1 => (
                vec![
                    TurnEvent::Session("s1".into()),
                    TurnEvent::ToolCall { id: "t1".into(), name: "Edit".into(), input: "{}".into() },
                    TurnEvent::ToolResult { id: "t1".into(), output: "ok".into(), is_error: false },
                ],
                TurnEnd::Limited { resets_at: Some(2000) },
            ),
            _ => {
                assert_eq!((req.resume.as_deref(), req.prompt.as_str()), (Some("s1"), CONTINUE_PROMPT));
                (vec![], TurnEnd::Done { session_id: Some("s1".into()), text: "pronto".into() })
            }
        });
        let uc = use_case(&world, engine);
        uc.execute("c1", "olá", &[], vec![], TurnControl::new().0).await.unwrap();
        world.store.set_limited("a", None).unwrap();
        uc.resume("c1", TurnControl::new().0).await.unwrap();
        assert_eq!(world.store.messages("c1").unwrap().last().unwrap().content, "pronto");
    }

    #[tokio::test]
    async fn writing_again_or_turning_the_option_off_leaves_nothing_parked() {
        let world = World::with_accounts(vec![sample("a", 1)]);
        let engine = ScriptedEngine::new(|_, _| (vec![], TurnEnd::Limited { resets_at: None }));
        let uc = use_case(&world, engine);
        uc.execute("c1", "olá", &[], vec![], TurnControl::new().0).await.unwrap();
        assert!(uc.parked.get("c1").is_some());
        world.store.set_limited("a", None).unwrap();
        uc.execute("c1", "outra coisa", &[], vec![], TurnControl::new().0).await.unwrap();
        // Parou de novo no limite, pela mensagem nova; com a opção desligada, não fica à espera.
        uc.parked.take("c1").unwrap();
        world.store.set_limited("a", None).unwrap();
        world.store.set_flag(flags::RESUME_ON_RESET, false).unwrap();
        uc.execute("c1", "mais uma", &[], vec![], TurnControl::new().0).await.unwrap();
        assert!(uc.parked.all().is_empty());
        assert_eq!(world.events.chat_events().last(), Some(&ChatEvent::Exhausted { resets_at: Some(1000 + DEFAULT_LIMIT_SECONDS), resumes: false }));
    }

    #[tokio::test]
    async fn does_not_switch_when_auto_switch_is_off() {
        let world = World::with_accounts(vec![sample("a", 1), sample("b", 2)]);
        world.store.set_flag(flags::AUTO_SWITCH, false).unwrap();
        let engine = ScriptedEngine::new(|_, _| (vec![], TurnEnd::Limited { resets_at: None }));
        let calls = engine.calls.clone();
        use_case(&world, engine).execute("c1", "olá", &[], vec![], TurnControl::new().0).await.unwrap();
        assert_eq!(*calls.lock().unwrap(), 1);
        assert!(matches!(world.events.chat_events().last(), Some(ChatEvent::Error { .. })));
        assert_eq!(world.store.all().unwrap()[0].limited_until, Some(1000 + DEFAULT_LIMIT_SECONDS));
    }

    #[tokio::test]
    async fn skips_account_that_needs_login() {
        let world = World::with_accounts(vec![sample("a", 1), sample("b", 2)]);
        let engine = ScriptedEngine::new(|_, n| match n {
            1 => (vec![], TurnEnd::AuthError("login".into())),
            _ => (vec![], TurnEnd::Done { session_id: None, text: "ok".into() }),
        });
        use_case(&world, engine).execute("c1", "olá", &[], vec![], TurnControl::new().0).await.unwrap();
        assert!(!world.store.all().unwrap()[0].auth_ok);
        assert!(world.store.messages("c1").unwrap()[1].content.contains("precisa de novo login"));
    }

    #[tokio::test]
    async fn adds_history_context_and_titles_first_message() {
        let world = World::with_accounts(vec![sample("a", 1)]);
        world.history.set(vec![Snippet { session_id: "h".into(), title: "Índices".into(), text: "btree".into() }]);
        let engine = ScriptedEngine::new(|req, _| {
            assert!(req.extra_system.as_deref().unwrap().contains("[Índices]"));
            (vec![], TurnEnd::Done { session_id: None, text: "ok".into() })
        });
        use_case(&world, engine).execute("c1", "Como indexar pedidos?", &[], vec![], TurnControl::new().0).await.unwrap();
        let events = world.events.chat_events();
        assert_eq!(events[0], ChatEvent::Title { title: "Como indexar pedidos?".into() });
        assert!(events.contains(&ChatEvent::Context { titles: vec!["Índices".into()] }));
        assert!(world.store.messages("c1").unwrap()[1].meta.as_deref().unwrap().contains("Índices"));
    }

    #[tokio::test]
    async fn resumed_session_gets_project_instructions_changed_after_it_opened() {
        use crate::application::ports::ProjectRepository;
        use crate::domain::project::Project;
        let world = World::with_accounts(vec![sample("a", 1)]);
        let mut project = Project { id: "p1".into(), name: "Loja".into(), instructions: String::new(), folder: None, isolate: true };
        ProjectRepository::save(&*world.store, &project).unwrap();
        world.store.set_project("c1", Some("p1")).unwrap();
        world.store.add_file("f1", "p1", "glossario.md", "SKU é o código.").unwrap();
        let engine = ScriptedEngine::new(|req, call| {
            match call {
                1 => assert_eq!(req.prompt, "oi", "sessão nova: as instruções vão no prompt de sistema"),
                2 => {
                    assert_eq!(crate::domain::chat::without_app_note(&req.prompt), "tudo bem?");
                    assert!(req.prompt.contains(LANGUAGE_GUIDE), "o CLI ignora o prompt de sistema ao retomar: o idioma segue na mensagem");
                    assert!(!req.prompt.contains("atualizadas"), "nada mudou desde que a sessão abriu");
                }
                3 => {
                    assert_eq!(req.resume.as_deref(), Some("s1"));
                    assert!(req.prompt.contains("Responda em português.") && req.prompt.ends_with("e agora?"));
                    assert!(!req.prompt.contains("SKU"), "o conhecimento não mudou e não é reenviado");
                    assert_eq!(crate::domain::chat::without_app_note(&req.prompt), "e agora?");
                }
                _ => {
                    assert_eq!(crate::domain::chat::without_app_note(&req.prompt), "de novo");
                    assert!(!req.prompt.contains("Responda em português."), "a sessão já recebeu as instruções novas");
                }
            }
            (vec![], TurnEnd::Done { session_id: Some("s1".into()), text: "ok".into() })
        });
        let uc = use_case(&world, engine);
        uc.execute("c1", "oi", &[], vec![], TurnControl::new().0).await.unwrap();
        uc.execute("c1", "tudo bem?", &[], vec![], TurnControl::new().0).await.unwrap();
        project.instructions = "Responda em português.".into();
        ProjectRepository::save(&*world.store, &project).unwrap();
        uc.execute("c1", "e agora?", &[], vec![], TurnControl::new().0).await.unwrap();
        uc.execute("c1", "de novo", &[], vec![], TurnControl::new().0).await.unwrap();
        assert_eq!(world.store.messages("c1").unwrap()[4].content, "e agora?", "a conversa mostra só o que o usuário escreveu");
    }

    #[tokio::test]
    async fn resumed_session_is_told_when_knowledge_content_changes_with_same_name_and_size() {
        use crate::application::ports::ProjectRepository;
        use crate::domain::project::Project;
        let world = World::with_accounts(vec![sample("a", 1)]);
        let project = Project { id: "p1".into(), name: "Loja".into(), instructions: String::new(), folder: None, isolate: true };
        ProjectRepository::save(&*world.store, &project).unwrap();
        world.store.set_project("c1", Some("p1")).unwrap();
        world.store.add_file("f1", "p1", "precos.csv", "a;1").unwrap();
        let engine = ScriptedEngine::new(|req, call| {
            match call {
                1 => assert_eq!(req.read_dirs, ["/dados/knowledge/p1"]),
                _ => assert!(req.prompt.contains("mudaram") && req.prompt.contains("- precos.csv (3 caracteres)")),
            }
            (vec![], TurnEnd::Done { session_id: Some("s1".into()), text: "ok".into() })
        });
        let uc = use_case(&world, engine);
        uc.execute("c1", "preço?", &[], vec![], TurnControl::new().0).await.unwrap();
        ProjectRepository::remove_file(&*world.store, "f1").unwrap();
        world.store.add_file("f2", "p1", "precos.csv", "a;2").unwrap();
        uc.execute("c1", "e agora?", &[], vec![], TurnControl::new().0).await.unwrap();
    }

    #[test]
    fn title_is_first_line_truncated() {
        assert_eq!(make_title("\n  Olá  \nresto"), "Olá");
        let long = "a".repeat(60);
        assert_eq!(make_title(&long).chars().count(), TITLE_MAX_CHARS + 1);
    }

    #[tokio::test]
    async fn records_tool_use_between_text_segments() {
        let world = World::with_accounts(vec![sample("a", 1)]);
        let engine = ScriptedEngine::new(|_, _| {
            let events = vec![
                TurnEvent::Delta("Vou ler o arquivo.".into()),
                TurnEvent::ToolCall { id: "t1".into(), name: "Read".into(), input: r#"{"file_path":"a.txt"}"#.into() },
                TurnEvent::ToolResult { id: "t1".into(), output: "conteúdo".into(), is_error: false },
                TurnEvent::ToolCall { id: "t2".into(), name: "Edit".into(), input: "{}".into() },
                TurnEvent::Delta("Pronto.".into()),
            ];
            (events, TurnEnd::Done { session_id: None, text: "Vou ler o arquivo.Pronto.".into() })
        });
        use_case(&world, engine).execute("c1", "olá", &[], vec![], TurnControl::new().0).await.unwrap();

        let messages = world.store.messages("c1").unwrap();
        let roles: Vec<&str> = messages.iter().map(|m| m.role.as_str()).collect();
        assert_eq!(roles, ["user", "assistant", "tool", "tool", "assistant"]);
        assert_eq!(messages[1].content, "Vou ler o arquivo.");
        assert!(messages[2].content.contains("\"output\":\"conteúdo\""));
        assert!(messages[3].content.contains("\"name\":\"Edit\"") && messages[3].content.contains("\"output\":null"));
        assert_eq!(messages[4].content, "Pronto.");
        assert_eq!(world.events.chat_events().iter().filter(|e| **e == ChatEvent::Step).count(), 3);
        let started = world.events.chat_events().iter().filter(|e| matches!(e, ChatEvent::ToolStart { .. })).count();
        assert_eq!(started, 2, "cada chamada aparece ao começar, antes do resultado");
    }

    #[tokio::test]
    async fn o_pedido_em_aberto_fica_guardado_ate_a_resposta() {
        let world = World::with_accounts(vec![sample("a", 1)]);
        let ask = |id: &str| TurnEvent::Permission { request_id: id.into(), tool: "AskUserQuestion".into(), input: "{}".into(), description: "Qual cor?".into() };
        let engine = ScriptedEngine::new(move |_, _| (vec![ask("r1"), ask("r2"), ask("r3"), TurnEvent::PermissionCancelled("r3".into())], TurnEnd::Cancelled));
        engine.hangs.lock().unwrap().push(1);
        let running = crate::application::RunningTurns::default();
        let control = running.start("c1").unwrap();
        let uc = use_case(&world, engine);
        let open = || -> Vec<String> {
            running.open_requests().into_iter().filter_map(|(id, r)| match r { ChatEvent::Permission { request_id, .. } => Some(format!("{id}:{request_id}")), _ => None }).collect()
        };
        let probe = async {
            while open() != ["c1:r1", "c1:r2"] {
                tokio::task::yield_now().await;
            }
            running.decide("c1", PermissionDecision::new("r1", true));
            while open() != ["c1:r2"] {
                tokio::task::yield_now().await;
            }
            running.cancel("c1");
        };
        let turn = uc.execute("c1", "olá", &[], vec![], control);
        let (sent, _) = tokio::time::timeout(std::time::Duration::from_secs(10), async { tokio::join!(turn, probe) }).await.expect("os pedidos em aberto não bateram");
        sent.unwrap();
        assert!(open().is_empty(), "com o processo encerrado, nada espera resposta");
    }

    #[tokio::test]
    async fn asks_permission_unless_tool_was_allowed_for_the_conversation() {
        let ask = || TurnEvent::Permission { request_id: "r1".into(), tool: "Edit".into(), input: "{}".into(), description: "a.txt".into() };
        let script = move |_: &TurnRequest, _| (vec![ask()], TurnEnd::Done { session_id: None, text: "ok".into() });

        let world = World::with_accounts(vec![sample("a", 1)]);
        let (control, _handle) = TurnControl::new();
        use_case(&world, ScriptedEngine::new(script)).execute("c1", "olá", &[], vec![], control).await.unwrap();
        assert!(world.events.chat_events().iter().any(|e| matches!(e, ChatEvent::Permission { tool, .. } if tool == "Edit")));

        let world = World::with_accounts(vec![sample("a", 1)]);
        world.store.allow_tool("c1", "Edit").unwrap();
        let engine = ScriptedEngine::new(script);
        let decisions = engine.decisions.clone();
        use_case(&world, engine).execute("c1", "olá", &[], vec![], TurnControl::new().0).await.unwrap();
        assert!(!world.events.chat_events().iter().any(|e| matches!(e, ChatEvent::Permission { .. })), "não pergunta de novo");
        assert_eq!(*decisions.lock().unwrap(), [PermissionDecision::new("r1", true)]);
    }

    #[tokio::test]
    async fn new_artifacts_always_ask_even_when_the_tool_was_allowed() {
        let ask = |id: &str, action: &str| TurnEvent::Permission { request_id: id.into(), tool: ARTIFACT_TOOL.into(), input: format!(r#"{{"action":"{action}"}}"#), description: String::new() };
        let script = move |_: &TurnRequest, _| (vec![ask("r1", "quickstart"), ask("r2", "publish")], TurnEnd::Done { session_id: None, text: "ok".into() });

        let world = World::with_accounts(vec![sample("a", 1)]);
        world.store.allow_tool("c1", ARTIFACT_TOOL).unwrap();
        let engine = ScriptedEngine::new(script);
        let decisions = engine.decisions.clone();
        use_case(&world, engine).execute("c1", "crie no Claude Design", &[], vec![], TurnControl::new().0).await.unwrap();
        assert_eq!(*decisions.lock().unwrap(), [PermissionDecision::new("r1", true)], "a consulta segue sozinha");
        let asked: Vec<String> = world.events.chat_events().iter().filter_map(|e| match e { ChatEvent::Permission { request_id, .. } => Some(request_id.clone()), _ => None }).collect();
        assert_eq!(asked, ["r2"], "publicar pergunta mesmo com o Artifact liberado na conversa");
    }

    #[tokio::test]
    async fn without_auto_switch_an_answered_question_ends_with_a_notice() {
        let world = World::with_accounts(vec![sample("pessoal", 1), sample("trabalho", 2)]);
        world.store.set_flag(flags::AUTO_SWITCH, false).unwrap();
        let engine = ScriptedEngine::new(|_, call| {
            assert_eq!(call, 1, "sem troca automática, nenhuma outra conta assume");
            let events = vec![TurnEvent::Session("s1".into()), TurnEvent::Delta("Agente lançado.".into()), TurnEvent::AwaitingBackground];
            (events, TurnEnd::Limited { resets_at: Some(5000) })
        });
        use_case(&world, engine).execute("c1", "olá", &[], vec![], TurnControl::new().0).await.unwrap();
        let roles: Vec<String> = world.store.messages("c1").unwrap().into_iter().map(|m| m.role).collect();
        assert_eq!(roles, ["user", "assistant", "notice"]);
        let events = world.events.chat_events();
        assert!(events.contains(&ChatEvent::Done { text: String::new() }));
        assert!(!events.iter().any(|e| matches!(e, ChatEvent::Error { .. })), "não termina com erro");
    }

    #[tokio::test]
    async fn an_answered_question_is_not_asked_again_when_the_session_cannot_continue() {
        let world = World::with_accounts(vec![sample("pessoal", 1), sample("trabalho", 2)]);
        let engine = ScriptedEngine::new(|_, call| match call {
            1 => {
                let events = vec![TurnEvent::Session("s1".into()), TurnEvent::Delta("Agente lançado.".into()), TurnEvent::AwaitingBackground];
                (events, TurnEnd::Limited { resets_at: Some(5000) })
            }
            2 => (vec![], TurnEnd::Failed("No conversation found with session ID s1".into())),
            _ => panic!("a pergunta já respondida não é refeita numa sessão nova"),
        });
        use_case(&world, engine).execute("c1", "olá", &[], vec![], TurnControl::new().0).await.unwrap();
        let roles: Vec<String> = world.store.messages("c1").unwrap().into_iter().map(|m| m.role).collect();
        assert_eq!(roles.last().map(String::as_str), Some("notice"));
        assert!(world.events.chat_events().contains(&ChatEvent::Done { text: String::new() }));
    }

    #[tokio::test]
    async fn artifact_changes_pass_when_edits_are_accepted() {
        let ask = TurnEvent::Permission { request_id: "r1".into(), tool: ARTIFACT_TOOL.into(), input: r#"{"action":"publish"}"#.into(), description: String::new() };
        let world = World::with_accounts(vec![sample("a", 1)]);
        world.store.set_permission_mode("c1", "acceptEdits").unwrap();
        let engine = ScriptedEngine::new(move |_, _| (vec![ask.clone()], TurnEnd::Done { session_id: None, text: "ok".into() }));
        let decisions = engine.decisions.clone();
        use_case(&world, engine).execute("c1", "crie no Claude Design", &[], vec![], TurnControl::new().0).await.unwrap();
        assert_eq!(*decisions.lock().unwrap(), [PermissionDecision::new("r1", true)]);
        assert!(!world.events.chat_events().iter().any(|e| matches!(e, ChatEvent::Permission { .. })), "não pergunta");
    }

    #[tokio::test]
    async fn keeps_a_title_the_conversation_already_has() {
        let world = World::with_accounts(vec![sample("a", 1)]);
        world.store.update("c1", Some("⏱ Resumo"), None, None).unwrap();
        let engine = ScriptedEngine::new(|_, _| (vec![], TurnEnd::Done { session_id: None, text: "ok".into() }));
        use_case(&world, engine).execute("c1", "Resuma o dia.", &[], vec![], TurnControl::new().0).await.unwrap();
        assert_eq!(world.conversation("c1").title, "⏱ Resumo");
        assert!(!world.events.chat_events().iter().any(|e| matches!(e, ChatEvent::Title { .. })));
    }

    #[tokio::test]
    async fn spares_the_account_near_its_limit_and_says_so() {
        let world = World::with_accounts(vec![sample("a", 1), sample("b", 2)]);
        let rate = RateInfo { status: "allowed".into(), resets_at: None, util_5h: Some(0.98), util_7d: None, resets_5h: Some(5000), resets_7d: None };
        world.store.set_usage("a", &rate).unwrap();
        let engine = ScriptedEngine::new(|req, _| {
            assert_eq!(req.config_dir, None);
            (vec![], TurnEnd::Done { session_id: None, text: "ok".into() })
        });
        use_case(&world, engine).execute("c1", "olá", &[], vec![], TurnControl::new().0).await.unwrap();
        let messages = world.store.messages("c1").unwrap();
        assert_eq!(messages[1].content, "A conta a está quase no limite · usando b");
        assert_eq!(messages[2].account_id.as_deref(), Some("b"));

        let engine = ScriptedEngine::new(|_, _| (vec![], TurnEnd::Done { session_id: None, text: "ok".into() }));
        use_case(&world, engine).execute("c1", "mais", &[], vec![], TurnControl::new().0).await.unwrap();
        let notices = world.store.messages("c1").unwrap().iter().filter(|m| m.role == ROLE_NOTICE).count();
        assert_eq!(notices, 1, "a mesma conta seguir atendendo não é novidade");
        assert_eq!(world.store.recent().unwrap().len(), 1);

        world.store.set_flag(flags::SWITCH_EARLY, false).unwrap();
        let engine = ScriptedEngine::new(|_, _| (vec![], TurnEnd::Done { session_id: None, text: "ok".into() }));
        use_case(&world, engine).execute("c1", "de novo", &[], vec![], TurnControl::new().0).await.unwrap();
        assert_eq!(world.store.messages("c1").unwrap().last().unwrap().account_id.as_deref(), Some("a"));
    }

    #[tokio::test]
    async fn sends_attachments_and_notes_them_on_the_user_message() {
        let world = World::with_accounts(vec![sample("a", 1)]);
        let engine = ScriptedEngine::new(|req, _| {
            assert_eq!(req.attachments, [Attachment::text("nota.md", "conteúdo")]);
            (vec![], TurnEnd::Done { session_id: None, text: "ok".into() })
        });
        use_case(&world, engine).execute("c1", "resuma", &["nota.md".into()], vec![], TurnControl::new().0).await.unwrap();
        let meta: serde_json::Value = serde_json::from_str(world.store.messages("c1").unwrap()[0].meta.as_deref().unwrap()).unwrap();
        assert_eq!(meta["attachments"][0], "nota.md");
        assert_eq!(meta["paths"][0], "nota.md", "o caminho fica guardado para reenviar");

        let pasted = Attachment { name: "colada.png".into(), kind: AttachmentKind::Image, media_type: "image/png".into(), data: "AAAA".into() };
        let engine = ScriptedEngine::new(|req, _| {
            assert_eq!(req.attachments.len(), 2, "arquivo escolhido e imagem colada");
            assert_eq!(req.attachments[1].name, "colada.png");
            (vec![], TurnEnd::Done { session_id: None, text: "ok".into() })
        });
        use_case(&world, engine).execute("c1", "veja", &["nota.md".into()], vec![pasted], TurnControl::new().0).await.unwrap();
        let meta: serde_json::Value = serde_json::from_str(world.store.messages("c1").unwrap()[2].meta.as_deref().unwrap()).unwrap();
        assert_eq!(meta["attachments"][1], "colada.png");
        assert_eq!(meta["images"][0]["data"], "AAAA", "a imagem colada fica guardada para reenviar");

        let missing = use_case(&world, ScriptedEngine::new(|_, _| unreachable!()))
            .execute("c1", "resuma", &["sumiu.txt".into()], vec![], TurnControl::new().0)
            .await;
        assert!(missing.is_err(), "arquivo ilegível impede o envio");
        assert_eq!(world.store.messages("c1").unwrap().len(), 4, "e nada é gravado");
    }
}
