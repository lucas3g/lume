//! Conduz o time do chat (ver `domain::team`): cada bot é uma etapa do mesmo turno, na própria conversa.

use super::{
    ports::Settings,
    prefs,
    send_message::{Ended, SendMessage, TeamStep, TEAM_REPORTS_PREFIX},
    AppError, AppResult, ChatEvent, TurnControl,
};
use crate::domain::{
    chat::{Attachment, Conversation, Message, ROLE_NOTICE, ROLE_TOOL, ROLE_USER},
    pipeline::{clip_diff, is_generated, parse_verdict, Verdict, MAX_ROUNDS},
    team::{files_in_diff, only_files, prompt, reports_note, without_verdict, Changes, Finished, Member, Progress, TeamConfig},
};

/// Onde o time parou em cada conversa: prefixo + id dela.
const PROGRESS_PREFIX: &str = "team_progress:";
/// Ferramentas que só consultam: um turno feito só delas não alterou nada.
const READERS: &[&str] = &["Read", "Grep", "Glob", "WebSearch", "WebFetch", "ToolSearch", "Skill", "AskUserQuestion", "ExitPlanMode", "TodoWrite"];
const EDITORS: &[&str] = &["Edit", "MultiEdit", "Write", "NotebookEdit"];

pub fn load_config(settings: &dyn Settings) -> TeamConfig {
    settings.text(prefs::TEAM).and_then(|t| serde_json::from_str::<TeamConfig>(&t).ok()).unwrap_or_default().filled()
}

pub fn save_config(settings: &dyn Settings, config: TeamConfig) -> AppResult<TeamConfig> {
    let config = config.into_stored().map_err(AppError)?;
    settings.set_text(prefs::TEAM, &serde_json::to_string(&config).map_err(|e| AppError(e.to_string()))?)?;
    Ok(config.filled())
}

/// Um comando do Claude Code ("/init", "/plugin:skill ..."), que precisa abrir a mensagem para valer.
/// Um caminho ("/Users/...") não é comando.
fn is_command(text: &str) -> bool {
    let word = text.split_whitespace().next().unwrap_or_default();
    word.strip_prefix('/').is_some_and(|name| !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | ':')))
}

impl SendMessage {
    /// Mensagem escrita pelo usuário: a primeira da conversa é atendida pelo time; as outras, como sempre.
    pub async fn execute_team(
        &self,
        conversation_id: &str,
        text: &str,
        attachment_paths: &[String],
        pasted: Vec<Attachment>,
        control: TurnControl,
    ) -> AppResult<()> {
        let conversation = self.conversations.get(conversation_id)?.ok_or_else(|| AppError("Conversa não encontrada.".into()))?;
        let previous = self.team_progress(conversation_id);
        // Um time que parou no meio (no limite das contas, ou com o app fechado) deixa o que já concluiu.
        if let Some(stopped) = previous.clone() {
            self.interrupt_team(conversation_id, stopped)?;
        }
        let config = load_config(&*self.settings);
        let messages = self.conversations.messages(conversation_id)?;
        let first = messages.is_empty() && conversation.cli_session_id.is_none();
        let progress = match previous.filter(|p| p.awaiting_answer) {
            _ if !config.enabled || is_command(text) => None,
            // A mensagem responde às perguntas que o Analista fez por escrito: ele analisa de novo.
            Some(p) => Some(Progress { request: format!("{}\n\nRespostas do usuário ao Analista:\n{text}", p.request), awaiting_answer: false, delivered: false, ..p }),
            None if first => {
                let before = self.snapshot(&conversation).await;
                Some(Progress::new(config.first(planning(&conversation)), text, messages.last().map_or(0, |m| m.id), before))
            }
            None => None,
        };
        let Some(progress) = progress else {
            return self.execute(conversation_id, text, attachment_paths, pasted, control).await;
        };
        // Como em `execute`: escrever de novo assume a conversa.
        self.parked.take(conversation_id)?;
        self.run_team(conversation_id, progress, text, attachment_paths, pasted, None, control).await
    }

    /// Roda as etapas a partir da gravada em `progress`. `resuming`: a etapa parou no limite das contas
    /// (ver `execute_turn`), e a mensagem do usuário já está na conversa.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn run_team(
        &self,
        id: &str,
        mut progress: Progress,
        text: &str,
        attachment_paths: &[String],
        pasted: Vec<Attachment>,
        mut resuming: Option<(bool, Option<i64>)>,
        mut control: TurnControl,
    ) -> AppResult<()> {
        // A mensagem que começou este turno: gravada pela primeira etapa, vem depois desta.
        let previous = self.conversations.messages(id)?.last().map_or(0, |m| m.id);
        let mut asked = resuming.and_then(|(_, asked)| asked);
        loop {
            self.save_progress(id, Some(&progress))?;
            let config = load_config(&*self.settings);
            // O modo pode mudar no meio (você troca no seletor ou aprova o plano).
            let conversation = self.conversations.get(id)?.ok_or_else(|| AppError("Conversa não encontrada.".into()))?;
            let member = progress.member;
            let changes = if member.has_own_session() { self.changes(&conversation, &progress).await? } else { Changes::default() };
            let settings = config.member(member);
            let mut material = progress.clone();
            if member.has_own_session() {
                // O que você escreveu no meio do turno só a sessão da conversa leu: também é pedido.
                for m in self.conversations.messages(id)?.iter().filter(|m| m.role == ROLE_USER && asked.is_some_and(|a| m.id > a)) {
                    material.request.push_str(&format!("\n\nDepois, o usuário escreveu:\n{}", m.content));
                }
            }
            // Quem confere numa sessão própria recebe o pedido junto do material, sem os anexos.
            let delivers = !progress.delivered && !member.has_own_session();
            let step = TeamStep { member, prompt: prompt(&material, &settings, delivers.then_some(text), planning(&conversation), &changes), config: settings, first: delivers };
            let (paths, images) = if member.has_own_session() { (&[][..], vec![]) } else { (attachment_paths, pasted.clone()) };
            let state = resuming.take().or_else(|| asked.map(|asked| (false, Some(asked))));
            let ended = match self.execute_turn(id, text, paths, images, &mut control, true, state, Some(&step)).await {
                Ok(ended) => ended,
                Err(e) => {
                    self.interrupt_team(id, progress)?;
                    return Err(e);
                }
            };
            progress.delivered |= delivers && ended != Ended::Parked;
            if asked.is_none() {
                asked = self.conversations.messages(id)?.iter().find(|m| m.id > previous && m.role == ROLE_USER).map(|m| m.id);
            }
            let answer = match ended {
                // O progresso fica gravado: o app continua desta etapa quando uma conta voltar.
                Ended::Parked => return Ok(()),
                Ended::Stopped => return self.interrupt_team(id, progress),
                Ended::PlanApproved => String::new(),
                // Sem plano aprovado (ex.: era só uma pergunta), a resposta do Planejador é a final.
                Ended::Done(text) if member == Member::Planner => {
                    self.close_team(id, &progress)?;
                    self.emit(id, ChatEvent::Done { text });
                    return Ok(());
                }
                Ended::Done(text) => text,
            };

            let verdict = parse_verdict(&answer);
            let said = if member.gives_verdict() { without_verdict(&answer) } else { answer.clone() };
            let mut done = Finished { rounds: progress.rounds, ..Default::default() };
            match member {
                Member::Analyst if verdict == Some(Verdict::Fail) => {
                    progress.awaiting_answer = true;
                    self.save_progress(id, Some(&progress))?;
                    self.emit(id, ChatEvent::Done { text: said });
                    return Ok(());
                }
                Member::Analyst => progress.analysis = Some(said.clone()),
                Member::Planner => progress.plan = self.approved_plan(id, progress.since)?,
                Member::Implementer => {
                    progress.implementation = Some(said.clone());
                    // Ele acabou de ler o que foi devolvido.
                    progress.reports.clear();
                    let changes = self.changes(&conversation, &progress).await?;
                    done.changed = !changes.files.is_empty() || !changes.diff.is_empty();
                }
                Member::Reviewer | Member::Qa | Member::CodeReview => {
                    done.changed = true;
                    done.returned = verdict == Some(Verdict::Fail);
                    progress.reports.push((member, said.clone()));
                    if member != Member::CodeReview && verdict.is_none() {
                        self.tell(id, &format!("O {} terminou sem dar um veredito: confira o que ele escreveu.", member.label()))?;
                    }
                }
            }
            done.planning = planning(&self.conversations.get(id)?.unwrap_or(conversation));
            let next = config.next(member, &done);
            if done.returned {
                if next == Some(Member::Implementer) {
                    progress.rounds += 1;
                    progress.problems = Some(said.clone());
                } else {
                    self.tell(id, &format!("O trabalho já voltou {MAX_ROUNDS} vezes ao Implementador: o time segue, e o que o {} apontou fica para você decidir.", member.label()))?;
                }
            }
            match next {
                Some(next) => progress.member = next,
                None => {
                    self.close_team(id, &progress)?;
                    self.emit(id, ChatEvent::Done { text: said });
                    return Ok(());
                }
            }
        }
    }

    /// Mostra na conversa quem assumiu.
    pub(super) fn announce_member(&self, id: &str, member: Member) -> AppResult<()> {
        let meta = serde_json::json!({ "member": member }).to_string();
        self.conversations.add_message(id, ROLE_NOTICE, member.label(), None, Some(&meta))?;
        self.emit(id, ChatEvent::Member { member });
        Ok(())
    }

    fn tell(&self, id: &str, text: &str) -> AppResult<()> {
        self.conversations.add_message(id, ROLE_NOTICE, text, None, None)?;
        self.emit(id, ChatEvent::Notice { text: text.into() });
        Ok(())
    }

    pub(super) fn team_progress(&self, id: &str) -> Option<Progress> {
        self.settings.text(&format!("{PROGRESS_PREFIX}{id}")).and_then(|t| serde_json::from_str(&t).ok())
    }

    fn save_progress(&self, id: &str, progress: Option<&Progress>) -> AppResult<()> {
        let key = format!("{PROGRESS_PREFIX}{id}");
        let text = progress.and_then(|p| serde_json::to_string(p).ok()).unwrap_or_default();
        if text.is_empty() && self.settings.text(&key).is_none_or(|t| t.is_empty()) {
            return Ok(());
        }
        self.settings.set_text(&key, &text)
    }

    /// O time acabou: os pareceres ficam para a sessão da conversa, que não os viu.
    fn close_team(&self, id: &str, progress: &Progress) -> AppResult<()> {
        self.save_progress(id, None)?;
        if !progress.reports.is_empty() {
            self.settings.set_text(&format!("{TEAM_REPORTS_PREFIX}{id}"), &reports_note(&progress.reports))?;
        }
        Ok(())
    }

    /// O time parou no meio da etapa de `progress.member`.
    fn interrupt_team(&self, id: &str, mut progress: Progress) -> AppResult<()> {
        if progress.member == Member::CodeReview {
            progress.reports.push((progress.member, "Foi interrompido no meio e pode ter alterado arquivos.".into()));
        }
        self.close_team(id, &progress)
    }

    /// Foto da pasta do projeto; a conversa comum não tem uma.
    async fn snapshot(&self, conversation: &Conversation) -> Option<String> {
        if !conversation.is_agent() {
            return None;
        }
        let (vcs, cwd) = (self.vcs.clone(), conversation.cwd.clone());
        tokio::task::spawn_blocking(move || vcs.snapshot(&cwd)).await.ok().flatten()
    }

    /// O que o time mudou desde o pedido: pelo git e pelas edições registradas na conversa.
    async fn changes(&self, conversation: &Conversation, progress: &Progress) -> AppResult<Changes> {
        let messages = self.conversations.messages(&conversation.id)?;
        let used: Vec<serde_json::Value> = team_tools(&messages, progress.since).collect();
        let mut files = vec![];
        for tool in &used {
            if tool["is_error"] == true || !EDITORS.iter().any(|e| tool["name"] == *e) {
                continue;
            }
            let input = &tool["input"];
            // O Codex altera vários arquivos numa edição só: cada um vem em `changes`.
            let paths: Vec<&str> = match input["changes"].as_array() {
                Some(changes) => changes.iter().filter_map(|c| c["path"].as_str()).collect(),
                None => input["file_path"].as_str().or(input["notebook_path"].as_str()).into_iter().collect(),
            };
            files.extend(paths.into_iter().map(|path| {
                std::path::Path::new(path).strip_prefix(&conversation.cwd).map_or(path.to_owned(), |p| p.to_string_lossy().into_owned())
            }));
        }
        // Rascunhos e o arquivo do plano não são o trabalho.
        let temp = std::env::temp_dir();
        files.retain(|f| !f.is_empty() && !f.contains(".claude/plans/") && !["/tmp/", "/private/tmp/"].iter().any(|t| f.starts_with(t)) && !std::path::Path::new(f).starts_with(&temp));

        let mut diff = String::new();
        // Sem nada que possa escrever, o que mudou na pasta não foi este time.
        let could_write = used.iter().any(|t| !READERS.iter().any(|r| t["name"] == *r));
        if let Some(before) = progress.before.as_ref().filter(|_| could_write)
            && let Some(now) = self.snapshot(conversation).await
            && now != *before
        {
            diff = self.vcs.diff_between(&conversation.cwd, before, &now).unwrap_or_default();
            if self.shares_folder(conversation, &messages, progress.since)? {
                // Outra conversa trabalhou na pasta: só conta o que este time registrou ter editado. Senão o
                // Code review mexeria no trabalho dela.
                diff = only_files(&diff, &files);
            } else {
                files.extend(files_in_diff(&diff).into_iter().filter(|f| !is_generated(f)));
            }
        }
        files.sort();
        files.dedup();
        Ok(Changes { files, diff: clip_diff(&diff) })
    }

    /// Outra conversa (ou etapa da esteira) pode ter alterado a mesma pasta depois do pedido.
    fn shares_folder(&self, conversation: &Conversation, messages: &[Message], since: i64) -> AppResult<bool> {
        let Some(asked) = messages.iter().find(|m| m.id > since).map(|m| m.id) else { return Ok(false) };
        let cwd = std::path::Path::new(&conversation.cwd);
        for other in self.conversations.list()? {
            let folder = std::path::Path::new(&other.cwd);
            if other.id == conversation.id || !(folder.starts_with(cwd) || cwd.starts_with(folder)) {
                continue;
            }
            // Os ids das mensagens crescem entre todas as conversas: maior que o do pedido é depois dele.
            if team_tools(&self.conversations.messages(&other.id)?, asked).any(|t| !READERS.iter().any(|r| t["name"] == *r)) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// O plano que o usuário aprovou por último, como o Planejador o apresentou.
    fn approved_plan(&self, id: &str, since: i64) -> AppResult<Option<String>> {
        let messages = self.conversations.messages(id)?;
        let plan = team_tools(&messages, since).filter(|t| t["name"] == "ExitPlanMode").last();
        Ok(plan.and_then(|t| t["input"]["plan"].as_str().map(str::to_owned)))
    }
}

fn team_tools(messages: &[Message], since: i64) -> impl Iterator<Item = serde_json::Value> {
    messages.iter().filter(move |m| m.id > since && m.role == ROLE_TOOL).filter_map(|m| serde_json::from_str(&m.content).ok())
}

/// A conversa está no modo plano, que só a sessão de agente tem.
fn planning(conversation: &Conversation) -> bool {
    conversation.is_agent() && conversation.permission_mode == "plan"
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        application::{fakes::*, ports::*, send_message::tests::use_case},
        domain::{
            account::{sample, Account, Provider},
            chat::{Injection, TurnEnd, TurnEvent, TurnRequest, KIND_AGENT},
        },
    };

    /// Uma sessão de agente "s" numa pasta de projeto, no modo dado.
    fn world(mode: &str) -> World {
        let world = World::with_accounts(vec![sample("pessoal", 1)]);
        ConversationRepository::insert(&*world.store, "s", "Nova sessão", "opus", "/projeto", KIND_AGENT, None).unwrap();
        world.store.set_permission_mode("s", mode).unwrap();
        world
    }

    fn done(session: &str, text: &str) -> TurnEnd {
        TurnEnd::Done { session_id: Some(session.into()), text: text.into() }
    }

    fn call(id: &str, name: &str, input: &str) -> Vec<TurnEvent> {
        vec![
            TurnEvent::ToolCall { id: id.into(), name: name.into(), input: input.into() },
            TurnEvent::ToolResult { id: id.into(), output: "ok".into(), is_error: false },
        ]
    }

    fn edit(id: &str) -> Vec<TurnEvent> {
        call(id, "Edit", r#"{"file_path":"/projeto/src/a.rs"}"#)
    }

    /// De que bot é o pedido que chegou ao motor.
    fn who(req: &TurnRequest) -> Member {
        Member::ALL.into_iter().find(|m| req.prompt.contains(&format!("você é o {} do time", m.label()))).expect("um bot do time")
    }

    async fn ask(uc: &SendMessage, text: &str) {
        uc.execute_team("s", text, &[], vec![], TurnControl::new().0).await.unwrap();
    }

    fn members(world: &World) -> Vec<Member> {
        world.events.chat_events().into_iter().filter_map(|e| match e { ChatEvent::Member { member } => Some(member), _ => None }).collect()
    }

    fn ends(world: &World) -> usize {
        world.events.chat_events().iter().filter(|e| matches!(e, ChatEvent::Done { .. })).count()
    }

    #[tokio::test]
    async fn first_question_goes_through_the_whole_team() {
        let world = world("auto");
        let engine = ScriptedEngine::new(|req, _| match who(req) {
            Member::Analyst => {
                assert_eq!((req.effort.as_str(), req.resume.as_deref()), ("medium", None));
                assert!(req.tools.contains("AskUserQuestion") && !req.tools.contains("Edit"), "pergunta, mas não edita");
                assert!(req.prompt.ends_with("exporte em CSV"));
                (vec![], done("s1", "Exportar a lista.\n\nVEREDITO: CLARO"))
            }
            Member::Implementer => {
                assert_eq!(req.resume.as_deref(), Some("s1"), "segue a sessão que o Analista abriu");
                (edit("t1"), done("s1", "Feito."))
            }
            m => {
                assert_eq!(req.resume, None, "ninguém confere o próprio código");
                assert!(req.prompt.contains("exporte em CSV") && req.prompt.contains("- src/a.rs"));
                assert_eq!(req.effort, if m == Member::Qa { "medium" } else { "high" });
                (vec![], done("outra", &format!("Parecer do {}.\nVEREDITO: APROVADO", m.label())))
            }
        });
        ask(&use_case(&world, engine), "exporte em CSV").await;

        assert_eq!(members(&world), [Member::Analyst, Member::Implementer, Member::Reviewer, Member::Qa, Member::CodeReview]);
        assert_eq!(ends(&world), 1, "a resposta só termina quando o último bot termina");
        assert_eq!(world.conversation("s").cli_session_id.as_deref(), Some("s1"), "a sessão dos que conferem não toma o lugar");
        let messages = world.store.messages("s").unwrap();
        assert_eq!(messages.iter().filter(|m| m.role == ROLE_USER).count(), 1);
        assert!(messages.iter().all(|m| !m.content.contains("VEREDITO")));
    }

    #[tokio::test]
    async fn the_next_message_is_a_plain_turn_that_knows_the_reports() {
        let world = world("auto");
        let engine = ScriptedEngine::new(|req, n| match n {
            1 => (vec![], done("s1", "VEREDITO: CLARO")),
            2 => (edit("t1"), done("s1", "Feito.")),
            3 | 4 => (vec![], done("x", "Visto.\nVEREDITO: APROVADO")),
            5 => (vec![], done("x", "Corrigi o separador.")),
            6 => {
                assert_eq!(req.resume.as_deref(), Some("s1"));
                assert!(req.prompt.contains("Corrigi o separador.") && req.prompt.ends_with("e agora?"));
                assert!(!req.prompt.contains("do time."));
                (vec![], done("s1", "Nada."))
            }
            _ => {
                assert!(!req.prompt.contains("Corrigi o separador."), "os pareceres vão uma vez só");
                (vec![], done("s1", "Ok."))
            }
        });
        let uc = use_case(&world, engine);
        for text in ["exporte em CSV", "e agora?", "obrigado"] {
            ask(&uc, text).await;
        }
        assert_eq!(members(&world).len(), 5);
        assert_eq!(ends(&world), 3);
    }

    #[tokio::test]
    async fn work_of_another_conversation_in_the_folder_is_not_checked() {
        let world = world("auto");
        ConversationRepository::insert(&*world.store, "b", "Outra", "opus", "/projeto", KIND_AGENT, None).unwrap();
        let store = world.store.clone();
        let engine = ScriptedEngine::new(move |req, _| match who(req) {
            Member::Analyst => (vec![], done("s1", "VEREDITO: CLARO")),
            _ => {
                let other = crate::domain::chat::tool_message("x", "Edit", r#"{"file_path":"/projeto/b.rs"}"#, Some("ok"), false);
                store.add_message("b", ROLE_TOOL, &other, None, None).unwrap();
                (call("t1", "Bash", r#"{"command":"git log"}"#), done("s1", "Foram 3 commits."))
            }
        });
        ask(&use_case(&world, engine), "quantos commits hoje?").await;
        assert_eq!(members(&world), [Member::Analyst, Member::Implementer], "a mudança é da outra conversa");
    }

    #[tokio::test]
    async fn a_plain_question_ends_without_checkers() {
        let world = world("auto");
        let engine = ScriptedEngine::new(|req, _| match who(req) {
            Member::Analyst => (vec![], done("s1", "VEREDITO: CLARO")),
            _ => ([call("t1", "Read", "{}"), vec![TurnEvent::Delta("São 3 telas.".into())]].concat(), done("s1", "São 3 telas.")),
        });
        ask(&use_case(&world, engine), "quantas telas existem?").await;
        assert_eq!(members(&world), [Member::Analyst, Member::Implementer]);
        assert_eq!(world.events.chat_events().last(), Some(&ChatEvent::Done { text: "São 3 telas.".into() }));
    }

    #[tokio::test]
    async fn plan_mode_goes_to_the_planner_and_the_approval_starts_the_implementer() {
        let world = world("plan");
        let store = world.store.clone();
        let engine = ScriptedEngine::new(move |req, _| match who(req) {
            Member::Analyst => {
                assert_eq!(req.permission_mode, "manual");
                (vec![], done("s1", "VEREDITO: CLARO"))
            }
            Member::Planner => {
                assert_eq!(req.permission_mode, "plan");
                // Aprovar troca o modo da conversa, como faz `decide_permission`.
                store.set_permission_mode("s", "acceptEdits").unwrap();
                (call("p1", "ExitPlanMode", r##"{"plan":"# Trocar o rótulo"}"##), done("s1", "não deveria seguir"))
            }
            Member::Implementer => {
                assert_eq!((req.permission_mode.as_str(), req.resume.as_deref()), ("acceptEdits", Some("s1")));
                assert!(req.prompt.contains("# Trocar o rótulo"));
                (vec![], done("s1", "Nada a mudar."))
            }
            m => panic!("{m:?} não deveria rodar"),
        });
        // O CLI segue trabalhando depois da aprovação, até o app o parar.
        engine.hangs.lock().unwrap().push(2);
        ask(&use_case(&world, engine), "troque o rótulo").await;
        assert_eq!(members(&world), [Member::Analyst, Member::Planner, Member::Implementer]);
        assert!(!world.events.chat_events().contains(&ChatEvent::Cancelled));
        assert_eq!(ends(&world), 1);
    }

    #[tokio::test]
    async fn an_approval_that_ends_by_itself_does_not_cancel_the_implementer() {
        let world = world("plan");
        let engine = ScriptedEngine::new(|req, _| match who(req) {
            Member::Planner => (call("p1", "ExitPlanMode", r#"{"plan":"x"}"#), done("s1", "")),
            _ => (vec![], done("s1", "VEREDITO: CLARO")),
        });
        // O Implementador espera um cancelamento que não pode vir.
        engine.hangs.lock().unwrap().push(3);
        let uc = use_case(&world, engine);
        let waited = tokio::time::timeout(std::time::Duration::from_millis(200), ask(&uc, "troque o rótulo")).await;
        assert!(waited.is_err());
        assert_eq!(members(&world).last(), Some(&Member::Implementer));
    }

    #[tokio::test]
    async fn written_questions_pause_the_team_until_the_answer() {
        let world = world("auto");
        let engine = ScriptedEngine::new(|req, n| match n {
            1 => (vec![], done("s1", "Qual separador?\nVEREDITO: VAGO")),
            2 => {
                assert_eq!((who(req), req.resume.as_deref()), (Member::Analyst, Some("s1")));
                assert!(req.prompt.ends_with("ponto e vírgula"));
                (vec![], done("s1", "VEREDITO: CLARO"))
            }
            _ => (vec![], done("s1", "Pronto.")),
        });
        let uc = use_case(&world, engine);
        ask(&uc, "exporte em CSV").await;
        assert_eq!(world.events.chat_events().last(), Some(&ChatEvent::Done { text: "Qual separador?".into() }));
        ask(&uc, "ponto e vírgula").await;
        assert_eq!(members(&world), [Member::Analyst, Member::Analyst, Member::Implementer]);
        assert!(uc.team_progress("s").is_none());
    }

    #[tokio::test]
    async fn returned_work_is_fixed_and_checked_again() {
        let world = world("auto");
        let engine = ScriptedEngine::new(|req, n| match (who(req), n) {
            (Member::Analyst, _) => (vec![], done("s1", "VEREDITO: CLARO")),
            (Member::Implementer, 2) => (edit("t1"), done("s1", "Feito.")),
            (Member::Reviewer, 3) => (vec![], done("x", "Falta o cabeçalho.\nVEREDITO: DEVOLVIDO")),
            (Member::Implementer, _) => {
                assert!(req.prompt.contains("Falta o cabeçalho.") && req.resume.as_deref() == Some("s1"));
                (edit("t2"), done("s1", "Corrigido."))
            }
            (Member::Reviewer, _) => {
                assert!(req.prompt.contains("devolvidos antes") && req.resume.is_none());
                (vec![], done("x", "VEREDITO: APROVADO"))
            }
            _ => (vec![], done("x", "VEREDITO: APROVADO")),
        });
        ask(&use_case(&world, engine), "exporte em CSV").await;
        use Member::*;
        assert_eq!(members(&world), [Analyst, Implementer, Reviewer, Implementer, Reviewer, Qa, CodeReview]);
    }

    #[tokio::test]
    async fn limit_on_every_account_resumes_at_the_same_bot() {
        let world = world("auto");
        let engine = ScriptedEngine::new(|req, n| match n {
            1 => (vec![], done("s1", "VEREDITO: CLARO")),
            2 => (edit("t1"), done("s1", "Feito.")),
            3 => (vec![TurnEvent::Session("x".into())], TurnEnd::Limited { resets_at: Some(900) }),
            _ => {
                assert_eq!(req.resume, None, "quem confere recomeça do zero");
                (vec![], done("y", "VEREDITO: APROVADO"))
            }
        });
        let uc = use_case(&world, engine);
        ask(&uc, "exporte em CSV").await;
        assert!(matches!(world.events.chat_events().last(), Some(ChatEvent::Exhausted { resumes: true, .. })));
        uc.resume("s", TurnControl::new().0).await.unwrap();
        use Member::*;
        assert_eq!(members(&world), [Analyst, Implementer, Reviewer, Reviewer, Qa, CodeReview]);
        assert_eq!(world.store.messages("s").unwrap().iter().filter(|m| m.role == ROLE_USER).count(), 1);
        assert_eq!(ends(&world), 1);
    }

    #[tokio::test]
    async fn writing_over_a_parked_team_keeps_its_reports() {
        let world = world("auto");
        let engine = ScriptedEngine::new(|req, n| match n {
            1 => (vec![], done("s1", "VEREDITO: CLARO")),
            2 => (edit("t1"), done("s1", "Feito.")),
            3 => (vec![], done("x", "Falta um teste.\nVEREDITO: APROVADO")),
            4 => (vec![], done("x", "VEREDITO: APROVADO")),
            5 => (vec![], TurnEnd::Limited { resets_at: Some(900) }),
            _ => {
                assert!(req.prompt.contains("Falta um teste.") && req.prompt.contains("pode ter alterado arquivos"));
                (vec![], done("s1", "Ok."))
            }
        });
        let uc = use_case(&world, engine);
        ask(&uc, "exporte em CSV").await;
        ask(&uc, "e agora?").await;
        assert_eq!(ends(&world), 1);
    }

    #[tokio::test]
    async fn another_service_gets_the_request_again() {
        let world = World::with_accounts(vec![sample("pessoal", 1), Account { provider: Provider::ChatGpt, ..sample("gpt", 2) }]);
        ConversationRepository::insert(&*world.store, "s", "Nova sessão", "opus", "/projeto", KIND_AGENT, None).unwrap();
        world.store.set_permission_mode("s", "auto").unwrap();
        let engine = ScriptedEngine::new(|req, n| match n {
            1 => (vec![], done("s1", "VEREDITO: CLARO")),
            2 => (vec![], TurnEnd::Limited { resets_at: Some(9000) }),
            _ => {
                assert_eq!((req.provider, req.resume.as_deref()), (Provider::ChatGpt, None));
                assert!(req.prompt.ends_with("exporte em CSV"));
                (vec![], done("g1", "Pronto."))
            }
        });
        ask(&use_case(&world, engine), "exporte em CSV").await;
        assert_eq!(ends(&world), 1);
    }

    #[tokio::test]
    async fn checkers_see_every_file_and_what_you_wrote_meanwhile() {
        let world = world("auto");
        let engine = ScriptedEngine::new(|req, n| match n {
            1 => (vec![], done("s1", "VEREDITO: CLARO")),
            2 => {
                let input = r#"{"file_path":"/projeto/a.rs, /projeto/b.rs","changes":[{"path":"/projeto/a.rs"},{"path":"/projeto/b.rs"}]}"#;
                (
                    [call("t1", "Edit", input), vec![TurnEvent::UserRead("m1".into())]].concat(),
                    done("s1", "VEREDITO: palavra do usuário"),
                )
            }
            3 => {
                assert!(req.prompt.contains("- a.rs\n- b.rs\n"));
                assert!(req.prompt.contains("use ponto e vírgula"));
                (vec![], done("x", "VEREDITO: APROVADO"))
            }
            _ => (vec![], done("x", "VEREDITO: APROVADO")),
        });
        let control = TurnControl::new().0;
        control.pending_users.lock().unwrap().insert("m1".into(), ("use ponto e vírgula".into(), None));
        use_case(&world, engine).execute_team("s", "exporte em CSV", &[], vec![], control).await.unwrap();
        assert!(world.store.messages("s").unwrap().iter().all(|m| m.content != "VEREDITO: APROVADO"));
    }

    #[tokio::test]
    async fn an_attachment_moved_by_the_team_does_not_stop_it() {
        /// O arquivo só existe até a primeira etapa.
        struct Moved(std::sync::Mutex<bool>);
        impl FileLoader for Moved {
            fn load(&self, path: &str) -> AppResult<Attachment> {
                match std::mem::replace(&mut *self.0.lock().unwrap(), true) {
                    false => Ok(Attachment::text(path, "conteúdo")),
                    true => Err(AppError("não foi possível abrir o arquivo.".into())),
                }
            }
        }
        let world = world("auto");
        let engine = ScriptedEngine::new(|req, n| match n {
            1 => {
                assert_eq!(req.attachments.len(), 1);
                (vec![], done("s1", "VEREDITO: CLARO"))
            }
            _ => (vec![], done("s1", "Pronto.")),
        });
        let mut uc = use_case(&world, engine);
        uc.files = std::sync::Arc::new(Moved(std::sync::Mutex::new(false)));
        uc.execute_team("s", "renomeie", &["nota.md".into()], vec![], TurnControl::new().0).await.unwrap();
        assert_eq!(ends(&world), 1);
    }

    #[tokio::test]
    async fn the_implementers_answer_is_kept_whole() {
        let world = world("auto");
        let engine = ScriptedEngine::new(|_, n| (vec![], done("s1", if n == 1 { "VEREDITO: CLARO" } else { "A linha é:\nVEREDITO: CLARO" })));
        ask(&use_case(&world, engine), "qual é a linha?").await;
        assert_eq!(world.events.chat_events().last(), Some(&ChatEvent::Done { text: "A linha é:\nVEREDITO: CLARO".into() }));
        assert_eq!(world.store.messages("s").unwrap().last().unwrap().content, "A linha é:\nVEREDITO: CLARO");
    }

    #[tokio::test]
    async fn cancelling_stops_the_whole_team() {
        let world = world("auto");
        let engine = ScriptedEngine::new(|_, _| (vec![], TurnEnd::Cancelled));
        let uc = use_case(&world, engine);
        ask(&uc, "exporte em CSV").await;
        assert_eq!(members(&world), [Member::Analyst]);
        assert_eq!(world.events.chat_events().last(), Some(&ChatEvent::Cancelled));
        assert!(uc.team_progress("s").is_none());
    }

    #[tokio::test]
    async fn commands_and_a_team_turned_off_are_plain_turns() {
        for (text, enabled) in [("/init", true), ("exporte em CSV", false)] {
            let world = world("auto");
            save_config(&*world.store, TeamConfig { enabled, ..Default::default() }).unwrap();
            let expected = text.to_owned();
            let engine = ScriptedEngine::new(move |req, _| {
                assert_eq!(req.prompt, expected);
                (vec![], done("s1", "ok"))
            });
            ask(&use_case(&world, engine), text).await;
            assert!(members(&world).is_empty());
        }
        assert!(is_command("/plugin:skill x") && !is_command("/Users/eu/a.txt está vazio") && !is_command("oi"));
    }

    #[tokio::test]
    async fn messages_wait_while_a_checker_works() {
        let world = world("auto");
        let engine = ScriptedEngine::new(|req, _| match who(req) {
            Member::Analyst => (vec![], done("s1", "VEREDITO: CLARO")),
            Member::Implementer => (edit("t1"), done("s1", "Feito.")),
            _ => (vec![], done("x", "VEREDITO: APROVADO")),
        });
        // O Revisor fica trabalhando até ser cancelado.
        engine.hangs.lock().unwrap().push(3);
        let uc = use_case(&world, engine);
        let running = crate::application::RunningTurns::default();
        let control = running.start("s").unwrap();
        let turn = uc.execute_team("s", "exporte em CSV", &[], vec![], control);
        let probe = async {
            while members(&world).last() != Some(&Member::Reviewer) {
                tokio::task::yield_now().await;
            }
            let read = running.inject("s", Injection { id: "m1".into(), prompt: "mais uma coisa".into(), attachments: vec![] }, None).unwrap().await;
            running.cancel("s");
            read
        };
        let (sent, read) = tokio::join!(turn, probe);
        sent.unwrap();
        assert_eq!(read, Ok(false), "a mensagem é do agente da conversa: espera na fila");
    }
}
