//! Esteira de bots: cria a execução, prepara a pasta de trabalho, roda cada etapa
//! numa sessão própria e decide a próxima pelo registro das anteriores.

use super::{
    parked::ParkedTurns,
    projects::free_worktree,
    ports::{
        AccountRepository, AgentRepository, Clock, ConversationRepository, EventSink, IdGenerator, ModelCatalog, PipelineRepository, ProjectRepository, Settings,
        StageRunner, VersionControl,
    },
    send_message::make_title,
    AppError, AppResult,
};
use crate::domain::ci::{ci_feedback, job_id, verdict, CiStatus, CiWatch, Verdict, CI_TIMEOUT_SECONDS, MAX_CI_FIXES, NO_CHECKS_GRACE_SECONDS};
use crate::domain::mcp::server_rule;
use crate::domain::permission::AUTO_APPROVE_PREFIX;
use crate::domain::{
    account::{ModelOption, Provider},
    chat::{Attachment, Message, TokenUsage, ARTIFACTS_PREFIX, ARTIFACT_TOOL, KIND_AGENT, NO_ACCOUNT_CONNECTORS_PREFIX, PIPELINE_STAGE_PREFIX, ROLE_ASSISTANT, ROLE_USER},
    pipeline::{
        branch_slug, clip_diff, created_task, is_generated, jira_site, task_ref, task_url, context_for, finished_status, hit_round_limit, starts_task, next_step, normalize_jira_key, implementer_round, rounds, session_to_continue, spent_seconds, stage_prompt, uses_jira,
        suggested_commit, pr_body, Delivered, Delivery, fix_request, fixing_review, parse_design_url, parse_findings, Finding, Next, ReviewPick, PipelineConfig, PipelineRun, Role, RunAgent, TierModels, MAX_IMAGES, MAX_IMAGE_BYTES, MAX_ROUNDS, RunStatus, StageRun, StageStatus, WorkMode, DEFAULT_BUDGET_MINUTES,
    },
    project::{folder_name, normalize_folder},
};
use serde::Serialize;
use std::{
    collections::{BTreeMap, HashSet},
    sync::{Arc, Mutex},
};

/// Minutos acrescentados ao orçamento quando o usuário retoma uma execução que o esgotou.
const EXTRA_BUDGET_MINUTES: i64 = 30;

/// Configuração da esteira de cada projeto, guardada como texto: prefixo + id do projeto.
const CONFIG_PREFIX: &str = "pipeline_config:";
/// Foto da pasta que o Revisor revisou por último em cada execução: a próxima revisão recebe só o que mudou depois dela.
const REVIEWED_PREFIX: &str = "pipeline_reviewed:";
/// Marca de que a cópia isolada da execução terminou de ser criada (sem ela, uma pasta no lugar é
/// de uma criação interrompida).
const WORKTREE_READY_PREFIX: &str = "pipeline_worktree_ready:";
/// Sessão que já ocupa esta parte do contexto do modelo não é continuada: a etapa abre uma nova, com o
/// resumo do que importa no prompt, em vez de reenviar uma conversa longa a cada chamada.
const MAX_RESUME_CONTEXT_PERCENT: i64 = 50;
/// Execução parada porque todas as contas atingiram o limite: quando a primeira deve voltar (0 sem
/// previsão). Com a marca, a esteira retoma sozinha quando uma conta voltar.
const RESUME_PREFIX: &str = "pipeline_resume:";
/// Conversa da etapa que parou no limite com trabalho feito: na retomada, a etapa continua a sessão
/// dela em vez de recomeçar (e reler tudo) numa nova.
const PARKED_STAGE_PREFIX: &str = "pipeline_parked_stage:";
/// Pedido à etapa que continua a sessão parada no limite.
const CONTINUE_STAGE_PROMPT: &str = "As contas atingiram o limite no meio desta etapa e agora voltaram. Continue exatamente de onde parou, sem refazer o que já foi feito; confira o estado atual dos arquivos antes de seguir e termine com a resposta que a etapa pede.";
/// Acompanhamento do CI do pull request da execução (JSON de `CiWatch`).
const CI_PREFIX: &str = "pipeline_ci:";
/// Mensagem do commit da correção do CI quando o Relator não sugere uma.
const CI_FIX_MESSAGE: &str = "Corrige o CI do pull request";
/// Modelo de task do Jira de todos os projetos (o de cada projeto vem antes).
const DEFAULT_TEMPLATE_KEY: &str = "pipeline_default_template";

pub struct ManagePipelines {
    pub pipelines: Arc<dyn PipelineRepository>,
    pub agents: Arc<dyn AgentRepository>,
    pub settings: Arc<dyn Settings>,
    pub catalog: Arc<dyn ModelCatalog>,
    pub accounts: Arc<dyn AccountRepository>,
    pub projects: Arc<dyn ProjectRepository>,
    pub conversations: Arc<dyn ConversationRepository>,
    pub vcs: Arc<dyn VersionControl>,
    pub events: Arc<dyn EventSink>,
    pub ids: Arc<dyn IdGenerator>,
    pub clock: Arc<dyn Clock>,
    /// Execuções sendo conduzidas agora (uma condução por execução).
    pub active: Mutex<HashSet<String>>,
    /// Execuções que o usuário mandou parar.
    pub cancelled: Mutex<HashSet<String>>,
    /// Reservar o nome da cópia e gravar a execução é um passo só: dois `start` ao mesmo tempo
    /// não ficam com a mesma cópia (ela só é criada depois, na condução).
    pub reserving: Mutex<()>,
    /// Turnos parados no limite de todas as contas: o da etapa vira a espera da execução.
    pub parked: Arc<ParkedTurns>,
}

/// Pedido de uma execução vindo da interface.
pub struct StartInput {
    pub project_id: String,
    pub jira_key: Option<String>,
    /// Site do Jira de onde a task foi escolhida, para o link quando o projeto não tem modelo de task.
    pub jira_site: Option<String>,
    pub title: String,
    pub request: String,
    pub budget_minutes: Option<i64>,
    /// Imagens coladas no pedido.
    pub images: Vec<Attachment>,
    /// Começar pelo design no Claude Design, com a sua aprovação antes do plano.
    pub design: bool,
    /// Sem task escolhida, o Relator cria uma no Jira no fim.
    pub create_jira: bool,
}

/// Execução com o registro das etapas, para a tela de acompanhamento.
#[derive(Debug, Clone, Serialize)]
pub struct RunDetail {
    #[serde(flatten)]
    pub run: PipelineRun,
    pub stages: Vec<StageRun>,
    /// Segundos já gastos pelos bots.
    pub spent_seconds: i64,
    /// Mensagem de commit sugerida pelo Relator.
    pub commit_message: Option<String>,
    /// Voltas máximas do Implementador antes de a esteira parar.
    pub max_rounds: i64,
    /// A execução parou no limite de voltas: retomar zera a contagem.
    pub round_limit: bool,
    /// Modelo de cada etapa (por id) em cada serviço.
    pub stage_models: BTreeMap<String, StageModels>,
    /// Tokens que cada etapa (por id) gastou; ausente se ainda nenhum turno dela terminou.
    pub stage_usage: BTreeMap<String, TokenUsage>,
    /// Tokens de todas as etapas somados.
    pub usage: TokenUsage,
    /// Parada no limite de todas as contas, esperando uma voltar para retomar sozinha.
    pub waiting_account: bool,
    /// Quando a primeira conta deve voltar, se o provedor informou.
    pub resume_at: Option<i64>,
    /// Acompanhamento do CI do pull request, se a entrega abriu um.
    pub ci: Option<CiWatch>,
}

/// Modelo com que a etapa roda em cada serviço: no Claude, o do agente (se tiver) ou o do
/// nível; nos outros, o escolhido para o nível (sem entrada, o padrão do CLI).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StageModels {
    pub claude: String,
    pub others: BTreeMap<String, String>,
}

/// Resposta final de um bot: a última mensagem do assistente depois do pedido.
/// Sem ela, o turno acabou sem resposta (limite de todas as contas, erro ou cancelamento).
pub fn final_answer(messages: &[Message]) -> AppResult<String> {
    let start = messages.iter().rposition(|m| m.role == ROLE_USER).map_or(0, |i| i + 1);
    messages[start..]
        .iter()
        .rev()
        .find(|m| m.role == ROLE_ASSISTANT && !m.content.trim().is_empty())
        .map(|m| m.content.clone())
        .ok_or_else(|| AppError("a etapa terminou sem resposta (limite de todas as contas, erro ou cancelamento).".into()))
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl ManagePipelines {
    pub fn list(&self) -> AppResult<Vec<PipelineRun>> {
        self.pipelines.runs()
    }

    pub fn detail(&self, id: &str) -> AppResult<RunDetail> {
        let run = self.get(id)?;
        let stages = self.pipelines.stages(id)?;
        let commit_message = stages
            .iter()
            .rev()
            .find(|s| s.role == Role::Reporter && s.status == StageStatus::Done)
            .and_then(|s| s.output.as_deref().and_then(suggested_commit));
        let mut stage_models = BTreeMap::new();
        // A etapa terminada tem o gasto guardado; a que roda ainda soma na conversa dela.
        let mut stage_usage = self.pipelines.stage_usage(id)?;
        for stage in stages.iter().filter(|s| s.status == StageStatus::Running && !s.conversation_id.is_empty()) {
            let spent = self.conversations.usage(&stage.conversation_id)?;
            if spent.total() > 0 {
                stage_usage.insert(stage.id.clone(), spent);
            }
        }
        let usage = stage_usage.values().fold(TokenUsage::default(), |mut sum, u| {
            sum.add(u);
            sum
        });
        for stage in stages.iter().filter(|s| !s.conversation_id.is_empty()) {
            let Some(conversation) = self.conversations.get(&stage.conversation_id)? else { continue };
            let claude = run.agents.get(&stage.role).and_then(|a| a.model.clone()).unwrap_or(conversation.model);
            let others = conversation.provider_models;
            stage_models.insert(stage.id.clone(), StageModels { claude, others });
        }
        let resume_at = self.waiting_since(id);
        Ok(RunDetail { ci: self.ci(id), waiting_account: resume_at.is_some(), resume_at: resume_at.filter(|t| *t > 0), stage_models, stage_usage, usage, max_rounds: MAX_ROUNDS, round_limit: hit_round_limit(&stages), spent_seconds: spent_seconds(&stages, self.clock.now()), commit_message, run, stages })
    }

    /// Como a esteira roda no projeto; sem configuração, todos os papéis com as regras padrão.
    /// Agentes apagados saem da resposta, para que salvar de novo não esbarre neles.
    pub fn config(&self, project_id: &str) -> AppResult<PipelineConfig> {
        let agents = self.role_agents(project_id)?.into_iter().map(|(role, agent)| (role, agent.id)).collect();
        Ok(PipelineConfig { agents, default_jira_template: self.default_template(), ..self.stored_config(project_id) })
    }

    /// Modelo de task do Jira de todos os projetos, se houver.
    pub fn default_template(&self) -> Option<String> {
        self.settings.text(DEFAULT_TEMPLATE_KEY).filter(|t| !t.trim().is_empty())
    }

    /// A configuração como foi gravada, sem conferir se os agentes ainda existem.
    fn stored_config(&self, project_id: &str) -> PipelineConfig {
        self.settings
            .text(&format!("{CONFIG_PREFIX}{project_id}"))
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn save_config(&self, project_id: &str, mut config: PipelineConfig) -> AppResult<PipelineConfig> {
        let clean = |t: Option<String>| t.map(|t| t.trim().to_owned()).filter(|t| !t.is_empty());
        config.jira_template = clean(config.jira_template);
        // O modelo padrão é de todos os projetos e tem o próprio caminho (`save_default_template`): salvar
        // um projeto não o regrava com o valor que a tela carregou.
        config.default_jira_template = None;
        self.projects.get(project_id)?.ok_or_else(|| AppError("Projeto não encontrado.".into()))?;
        config.validate().map_err(AppError)?;
        for id in config.agents.values() {
            self.agents.get(id)?.ok_or_else(|| AppError("Agente não encontrado.".into()))?;
        }
        config.skipped.sort();
        config.skipped.dedup();
        let text = serde_json::to_string(&config).map_err(|e| AppError(e.to_string()))?;
        self.settings.set_text(&format!("{CONFIG_PREFIX}{project_id}"), &text)?;
        Ok(PipelineConfig { default_jira_template: self.default_template(), ..config })
    }

    /// Modelo de task do Jira de todos os projetos (vazio apaga). Devolve o que ficou salvo.
    pub fn save_default_template(&self, template: Option<String>) -> AppResult<Option<String>> {
        let template = template.map(|t| t.trim().to_owned()).filter(|t| !t.is_empty());
        PipelineConfig { default_jira_template: template.clone(), ..Default::default() }.validate().map_err(AppError)?;
        self.settings.set_text(DEFAULT_TEMPLATE_KEY, template.as_deref().unwrap_or_default())?;
        Ok(template)
    }

    /// Agentes da configuração que ainda existem (um agente apagado volta às regras padrão).
    fn role_agents(&self, project_id: &str) -> AppResult<BTreeMap<Role, crate::domain::extension::Agent>> {
        let mut out = BTreeMap::new();
        for (role, id) in self.stored_config(project_id).agents {
            if let Some(agent) = self.agents.get(&id)? {
                out.insert(role, agent);
            }
        }
        Ok(out)
    }

    /// Modelo de cada nível em cada serviço (vale para todos os projetos).
    pub fn models(&self) -> TierModels {
        self.settings.text(super::prefs::PIPELINE_MODELS).and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
    }

    /// Visual dos bonecos do escritório que o usuário configurou (papel sem visual fica com o padrão).
    pub fn looks(&self) -> crate::domain::office::OfficeLooks {
        self.settings.text(super::prefs::OFFICE_LOOKS).and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
    }

    pub fn save_looks(&self, looks: crate::domain::office::OfficeLooks) -> AppResult<crate::domain::office::OfficeLooks> {
        // Só papéis que existem; o resto seria guardado sem nunca aparecer.
        let looks: crate::domain::office::OfficeLooks =
            looks.into_iter().filter(|(role, _)| Role::parse(role).is_some()).map(|(role, look)| (role, look.normalized())).collect();
        let text = serde_json::to_string(&looks).map_err(|e| AppError(e.to_string()))?;
        self.settings.set_text(super::prefs::OFFICE_LOOKS, &text)?;
        Ok(looks)
    }

    /// Modelos que o CLI do serviço aceita, para escolher em uma lista.
    pub async fn cli_models(&self, provider: Provider) -> AppResult<Vec<ModelOption>> {
        let account = self.accounts.all()?.into_iter().find(|a| a.provider == provider && a.enabled && a.auth_ok);
        self.catalog.models(provider, account.and_then(|a| a.config_dir).as_deref()).await
    }

    pub fn save_models(&self, models: TierModels) -> AppResult<TierModels> {
        let models = models.normalized().map_err(AppError)?;
        let text = serde_json::to_string(&models).map_err(|e| AppError(e.to_string()))?;
        self.settings.set_text(super::prefs::PIPELINE_MODELS, &text)?;
        Ok(models)
    }

    /// Link da task no site do Jira do modelo (o modelo dado por link diz o endereço do site).
    fn link_for(&self, template: Option<&str>, key: &str) -> Option<String> {
        let (_, site) = task_ref(template?)?;
        Some(task_url(&site?, key))
    }

    /// Imagens coladas no pedido da execução.
    pub fn images(&self, run_id: &str) -> AppResult<Vec<Attachment>> {
        self.pipelines.images(run_id)
    }

    /// Cria a execução e prepara a pasta de trabalho. A condução começa com `advance`.
    pub fn start(&self, input: StartInput) -> AppResult<PipelineRun> {
        let project = self.projects.get(&input.project_id)?.ok_or_else(|| AppError("Projeto não encontrado.".into()))?;
        let folder = project
            .folder
            .clone()
            .ok_or_else(|| AppError("A esteira precisa de um projeto com pasta no computador.".into()))?;
        let jira_key = match input.jira_key.as_deref().map(str::trim).filter(|k| !k.is_empty()) {
            Some(key) => Some(normalize_jira_key(key).ok_or_else(|| AppError("Chave do Jira inválida (ex.: LUME-142).".into()))?),
            None => None,
        };
        let request = input.request.trim();
        let title = match (input.title.trim(), &jira_key) {
            ("", Some(key)) => key.clone(),
            // Só o pedido escrito: o título vem da primeira linha dele.
            ("", None) if !request.is_empty() => make_title(request),
            ("", None) => return Err(AppError("Informe a chave da task do Jira ou descreva o que fazer.".into())),
            (title, _) => title.to_owned(),
        };
        if jira_key.is_none() && request.is_empty() && title.chars().count() < 12 {
            return Err(AppError("Descreva o que os bots devem fazer.".into()));
        }
        check_images(&input.images)?;
        let stored = self.stored_config(&project.id);
        // Sem modelo no projeto, vale o padrão: o Relator cria a task quando não há uma escolhida.
        let jira_template = stored.jira_template.or_else(|| self.default_template());
        let (mut skipped, efforts) = (stored.skipped, stored.efforts);
        if !input.design {
            skipped.extend(Role::OPT_IN);
        }
        let jira_url = jira_key.as_deref().and_then(|key| {
            self.link_for(jira_template.as_deref(), key)
                .or_else(|| Some(task_url(&jira_site(input.jira_site.as_deref()?)?, key)))
        });
        let agents = self
            .role_agents(&project.id)?
            .into_iter()
            .map(|(role, a)| (role, RunAgent { id: a.id, name: a.name, model: a.model }))
            .collect();
        let id = self.ids.new_id();
        // Com git na pasta, a esteira trabalha numa cópia isolada (ou na própria pasta, se o projeto
        // pedir); sem git, direto na pasta.
        let has_git = self.vcs.is_repo(&folder);
        let base_branch = if has_git { self.vcs.current_branch(&folder) } else { None };
        let base_commit = if has_git { self.vcs.head(&folder) } else { None };
        // Direto na pasta, o commit do fim leva tudo que estiver pendente: começar com alterações
        // suas misturaria o seu trabalho com o dos bots.
        if has_git && !project.isolate && !self.vcs.status(&folder).files.is_empty() {
            return Err(AppError(
                "A pasta do projeto tem alterações sem commit: faça o commit ou guarde-as (git stash) antes, ou ligue a cópia isolada no projeto.".into(),
            ));
        }
        let _reserving = lock(&self.reserving);
        let (mode, workdir, branch) = match (has_git, project.isolate) {
            (true, true) => {
                // Só reserva o nome: criar a cópia (checkout de todo o projeto) fica para a condução, em
                // segundo plano, e o clique não espera por ela.
                let (path, branch) = self.reserve_worktree(&folder, &branch_slug(jira_key.as_deref(), &id))?;
                (WorkMode::Worktree, path, Some(branch))
            }
            (true, false) => (WorkMode::InPlace, normalize_folder(&folder), None),
            (false, _) => (WorkMode::Direct, normalize_folder(&folder), None),
        };
        let now = self.clock.now();
        let run = PipelineRun {
            id,
            project_id: project.id,
            jira_key,
            title,
            request: request.to_owned(),
            status: RunStatus::Running,
            mode,
            workdir,
            branch,
            base_branch,
            base_commit,
            delivered: None,
            rounds: 0,
            skipped,
            agents,
            image_count: input.images.len() as i64,
            jira_template,
            jira_url,
            efforts,
            budget_minutes: input.budget_minutes.filter(|m| *m > 0).unwrap_or(DEFAULT_BUDGET_MINUTES),
            design: input.design,
            create_jira: input.create_jira,
            note: None,
            created_at: now,
            updated_at: now,
        };
        self.pipelines.save_run(&run)?;
        self.pipelines.save_images(&run.id, &input.images)?;
        self.events.pipeline_changed(&run);
        Ok(run)
    }

    /// Nome da cópia isolada ao lado da pasta do projeto: pasta "<projeto>-<slug>", ramo "lume/<slug>".
    /// As cópias de outras execuções contam como usadas (a de uma que acabou de começar ainda não existe).
    fn reserve_worktree(&self, folder: &str, slug: &str) -> AppResult<(String, String)> {
        let base = folder_name(folder);
        // As entregues com a cópia removida (e o ramo apagado) liberam o nome.
        let taken: Vec<String> = self
            .pipelines
            .runs()?
            .into_iter()
            .filter(|r| r.mode == WorkMode::Worktree && r.delivered.as_ref().is_none_or(|d| !d.worktree_removed))
            .map(|r| r.workdir)
            .collect();
        free_worktree(&*self.vcs, folder, &taken, |n| {
            let suffix = if n == 1 { slug.to_owned() } else { format!("{slug}-{n}") };
            (format!("{base}-{suffix}"), format!("lume/{suffix}"))
        })
    }

    /// Conduz a execução até uma parada: aprovação, fim, falha ou cancelamento.
    pub async fn advance(&self, run_id: &str, runner: &dyn StageRunner) -> AppResult<()> {
        loop {
            if !lock(&self.active).insert(run_id.to_owned()) {
                return Ok(());
            }
            let result = self.drive(run_id, runner).await;
            // Sair da condução e ver se chegou um cancelamento é um passo só para `cancel`.
            let cancel_pending = {
                let mut active = lock(&self.active);
                active.remove(run_id);
                lock(&self.cancelled).contains(run_id)
            };
            if let (Err(e), Ok(mut run)) = (&result, self.get(run_id))
                && !run.status.is_finished()
            {
                self.finish(&mut run, RunStatus::Failed, Some(e.0.clone()))?;
            }
            if cancel_pending {
                // O pedido chegou enquanto a condução saía: cancela como uma execução parada.
                self.cancel(run_id, runner)?;
                return result;
            }
            // Retomada ou aprovação enquanto a condução saía: a chamada delas achou esta
            // ainda ativa e desistiu, então esta continua.
            let resumed = result.is_ok()
                && self.get(run_id).is_ok_and(|r| {
                    r.status == RunStatus::Running && self.pipelines.stages(run_id).is_ok_and(|s| next_step(&s, &r.skipped) != Next::Wait)
                });
            if !resumed {
                return result;
            }
        }
    }

    /// Cria a cópia isolada reservada no `start`, antes da primeira etapa (fora da thread do tokio:
    /// o checkout de um projeto grande leva segundos).
    async fn create_worktree(&self, run_id: &str) -> AppResult<()> {
        let run = self.get(run_id)?;
        let Some(branch) = run.branch.clone().filter(|_| run.mode == WorkMode::Worktree && run.status == RunStatus::Running) else {
            return Ok(());
        };
        // Pronta (marca gravada ao criar) ou de antes desta marca (já com etapas): nada a fazer.
        let ready_key = format!("{WORKTREE_READY_PREFIX}{run_id}");
        if self.settings.flag(&ready_key, false) || !self.pipelines.stages(run_id)?.is_empty() {
            return Ok(());
        }
        let project = self.projects.get(&run.project_id)?.ok_or_else(|| AppError("Projeto não encontrado.".into()))?;
        let folder = project.folder.ok_or_else(|| AppError("A esteira precisa de um projeto com pasta no computador.".into()))?;
        let vcs = self.vcs.clone();
        let (workdir, base) = (run.workdir.clone(), run.base_commit.clone());
        tokio::task::spawn_blocking(move || {
            // A pasta sem a marca é de uma criação interrompida (o app fechou no meio do checkout): o
            // nome foi reservado livre e nenhuma etapa rodou, então nada dos bots se perde.
            if std::path::Path::new(&workdir).exists() {
                vcs.discard_worktree(&folder, &workdir, &branch);
            }
            // Do commit gravado no início: commits seus feitos depois não viram trabalho dos bots.
            vcs.add_worktree(&folder, &workdir, &branch, base.as_deref())
        })
        .await
        .map_err(|e| AppError(format!("Não foi possível criar a cópia isolada: {e}")))??;
        self.settings.set_flag(&ready_key, true)
    }

    async fn drive(&self, run_id: &str, runner: &dyn StageRunner) -> AppResult<()> {
        self.create_worktree(run_id).await?;
        loop {
            let mut run = self.get(run_id)?;
            if run.status != RunStatus::Running {
                return Ok(());
            }
            if lock(&self.cancelled).remove(run_id) {
                return self.finish(&mut run, RunStatus::Cancelled, Some("Cancelada por você.".into()));
            }
            let stages = self.pipelines.stages(run_id)?;
            let role = match next_step(&stages, &run.skipped) {
                Next::Wait => return Ok(()),
                Next::Finish(status, note) => return self.finish(&mut run, status, note),
                Next::AskApproval => return self.ask_approval(&mut run, &stages, Role::Approval),
                Next::AskDesignApproval => return self.ask_approval(&mut run, &stages, Role::DesignApproval),
                Next::AskChoice => return self.ask_choice(&mut run, &stages),
                Next::Run(role) => role,
            };
            if spent_seconds(&stages, self.clock.now()) >= run.budget_minutes * 60 {
                let note = format!("O orçamento de {} minutos acabou antes de {}.", run.budget_minutes, role.label());
                return self.finish(&mut run, RunStatus::Failed, Some(note));
            }
            self.run_stage(&mut run, &stages, role, runner).await?;
        }
    }

    async fn run_stage(&self, run: &mut PipelineRun, stages: &[StageRun], role: Role, runner: &dyn StageRunner) -> AppResult<()> {
        let mut ctx = context_for(stages);
        // A etapa parou no limite com trabalho feito: continua a mesma sessão, de qualquer tamanho
        // (refazer o trabalho sairia mais caro que reprocessar o contexto uma vez).
        let parked_key = format!("{PARKED_STAGE_PREFIX}{}", run.id);
        let parked_conversation = self.settings.text(&parked_key).filter(|t| !t.is_empty());
        let continuing = match &parked_conversation {
            Some(id) if stages.last().is_some_and(|s| s.role == role && s.status == StageStatus::Failed && &s.conversation_id == id) => {
                self.conversations.get(id)?.filter(|c| c.cli_session_id.is_some()).map(|c| c.id)
            }
            _ => None,
        };
        // A marca só sai quando a continuação termina: se o app fechar ou o turno falhar no meio dela,
        // a próxima retomada ainda continua a sessão.
        if parked_conversation.is_some() && continuing.is_none() {
            self.settings.set_text(&parked_key, "")?;
        }
        // Rodando de novo, o papel continua a sessão da passagem anterior (o que já leu vem do cache),
        // a não ser que ela não possa ser retomada ou já esteja grande demais.
        let resumed = match session_to_continue(role, stages).filter(|_| continuing.is_none()) {
            Some(id) => self
                .conversations
                .get(id)?
                .filter(|c| c.cli_session_id.is_some() && c.context_percent.unwrap_or(0) < MAX_RESUME_CONTEXT_PERCENT)
                .map(|c| c.id),
            None => continuing.clone(),
        };
        ctx.resumed = resumed.is_some();
        let mut reviewed = None;
        if role == Role::Reviewer {
            let now = self.vcs.snapshot(&run.workdir);
            let before = self.settings.text(&format!("{REVIEWED_PREFIX}{}", run.id)).filter(|t| !t.is_empty());
            // Só quem continua a sessão já viu o resto: numa sessão nova, o Revisor recebe a alteração inteira.
            let since = match (before.filter(|_| ctx.resumed), now.as_deref()) {
                (Some(from), Some(to)) => self.vcs.diff_between(&run.workdir, &from, to).ok(),
                _ => None,
            };
            // Sem revisão anterior (ou sem git), vai o diff inteiro. Sem nada novo desde ela, nenhum diff:
            // o Revisor confere nos arquivos o que tinha sido apontado.
            ctx.diff_since_review = since.is_some();
            ctx.diff = match since {
                Some(d) if d.trim().is_empty() => None,
                Some(d) => Some(clip_diff(&d)),
                None => self.diff(&run.workdir),
            };
            reviewed = now;
        }
        // Os prints do último ajuste vão ao Implementador na primeira passagem depois dele, mesmo na
        // sessão continuada (que já viu as imagens do pedido, mas não estas).
        let feedback_images = match feedback_awaiting_implementer(role, stages).filter(|_| continuing.is_none()) {
            Some(stage_id) => self.pipelines.images(&feedback_images_key(&run.id, stage_id))?,
            None => vec![],
        };
        let mut prompt = if continuing.is_some() { CONTINUE_STAGE_PROMPT.to_owned() } else { stage_prompt(role, run, &ctx) };
        if !feedback_images.is_empty() {
            prompt.push_str(&format!(
                "\nO usuário anexou ao ajuste {} imagem(ns) (prints do que não funcionou): use-as para entender o problema.",
                feedback_images.len()
            ));
        }
        let conversation_id = match &resumed {
            Some(id) => id.clone(),
            None => {
                let id = self.ids.new_id();
                let label = run.jira_key.clone().unwrap_or_else(|| run.title.clone());
                // Cada serviço tem os próprios modelos: o do Claude fica na conversa; os dos outros
                // ficam na conversa também, para valer se a conta trocar para o ChatGPT ou o Gemini no meio.
                let models = self.models();
                let claude_model = models.model(Provider::Claude, role.tier()).unwrap_or_default();
                self.conversations.insert(&id, &format!("🤖 {} · {label}", role.label()), &claude_model, &run.workdir, KIND_AGENT, None)?;
                let others = models.others(role.tier());
                if !others.is_empty() {
                    self.conversations.set_provider_models(&id, &others)?;
                }
                id
            }
        };
        // Na sessão continuada, o gasto que já estava nela (passagens anteriores e o que você conversou
        // com o bot) não é desta etapa.
        let spent_before = if resumed.is_some() { self.conversations.usage(&conversation_id)? } else { TokenUsage::default() };
        self.conversations.set_project(&conversation_id, Some(&run.project_id))?;
        self.conversations.set_permission_mode(&conversation_id, role.permission_mode())?;
        // Os pedidos de permissão que não são críticos o app aprova sozinho: só as perguntas, os planos e as
        // ações críticas chegam a você (além das suas paradas de aprovação, que não são do CLI).
        self.settings.set_flag(&format!("{AUTO_APPROVE_PREFIX}{conversation_id}"), true)?;
        // No ChatGPT ninguém aprova no meio do turno: o Relator, que comenta e muda o status da task,
        // já sai com as pontes do Jira liberadas. Os outros papéis só leem.
        // A primeira etapa a pegar a task escolhida a move para "Em andamento": ela também precisa escrever no Jira.
        if role == Role::Reporter || starts_task(role, run, &ctx) {
            for bridge in super::extensions::load_bridges(&*self.settings).iter().filter(|b| b.is_jira()) {
                self.conversations.allow_tool(&conversation_id, &server_rule(&bridge.server_name()))?;
            }
        }
        // O agente do papel soma as instruções, o modelo e as skills dele às regras fixas do papel.
        // O agente é o escolhido quando a execução começou; se foi apagado depois, vale a regra padrão.
        let mut with_agent = false;
        if let Some(agent) = run.agents.get(&role)
            && self.agents.get(&agent.id)?.is_some()
        {
            self.conversations.set_agent(&conversation_id, Some(&agent.id))?;
            with_agent = true;
        }
        if let Some(effort) = run.efforts.get(&role) {
            self.conversations.set_effort(&conversation_id, effort)?;
        }
        // Quem não usa o Jira roda sem os conectores da conta: os nomes das ferramentas e as instruções
        // deles (uns 7 a 10 mil tokens) seriam relidos em toda chamada. Os do projeto continuam. A etapa
        // com agente próprio fica com eles: as instruções dele podem contar com algum (Figma, Slack...).
        // Vale só durante a etapa: conversar com o bot depois traz os conectores de volta.
        let without_connectors = !uses_jira(role, run, &ctx) && !with_agent;
        // O Claude Design só para o Designer, que publica sem pedir. Quem planeja e implementa recebe a
        // especificação completa no prompt: não precisa (nem conseguiria, se o design é de outra conta) abrir
        // o artifact, e não pode sobrescrever o design aprovado.
        if role == Role::Designer {
            self.conversations.allow_tool(&conversation_id, ARTIFACT_TOOL)?;
            self.settings.set_flag(&format!("{ARTIFACTS_PREFIX}{conversation_id}"), true)?;
        }
        // A volta do Implementador é o número de passagens dele antes desta; a que aplica as
        // correções do code review fica na volta em que já estava.
        let round = if role == Role::Implementer && !fixing_review(stages) { implementer_round(stages) } else { rounds(stages) };
        let mut stage = StageRun {
            id: self.ids.new_id(),
            run_id: run.id.clone(),
            role,
            round,
            status: StageStatus::Running,
            conversation_id: conversation_id.clone(),
            input: prompt.clone(),
            output: None,
            started_at: self.clock.now(),
            finished_at: None,
        };
        self.pipelines.save_stage(&stage)?;
        run.rounds = round;
        self.touch(run)?;

        // Durante a etapa, o turno leva só as ferramentas do papel e nada do contexto da conversa comum.
        // Terminada ela, conversar com o bot volta a ter tudo. Nada que possa falhar fica entre ligar e
        // desligar as marcas: um erro no meio as deixaria valendo para a conversa com o bot.
        if without_connectors {
            self.settings.set_flag(&format!("{NO_ACCOUNT_CONNECTORS_PREFIX}{conversation_id}"), true)?;
        }
        self.settings.set_text(&format!("{PIPELINE_STAGE_PREFIX}{conversation_id}"), role.key())?;
        // Um cancelamento que chegou antes de o turno existir não teria turno para interromper.
        let result = if lock(&self.cancelled).contains(&run.id) {
            Err(AppError("Cancelada por você.".into()))
        } else {
            // A sessão continuada já viu as imagens.
            let images = if role.sees_images() && run.image_count > 0 && !ctx.resumed { self.pipelines.images(&run.id) } else { Ok(vec![]) };
            match images {
                Ok(mut images) => {
                    images.extend(feedback_images);
                    runner.run(&conversation_id, &prompt, images).await
                }
                Err(e) => Err(e),
            }
        };
        self.clear_stage_marks(&conversation_id)?;
        let cancelled = lock(&self.cancelled).contains(&run.id);
        // A espera de conta é só deste turno: tirada já, não sobra para outra etapa da mesma conversa.
        let parked = self.parked.take(&conversation_id)?;
        (stage.status, stage.output) = match result {
            _ if cancelled => (StageStatus::Cancelled, Some("Cancelada por você.".into())),
            // Parou no limite com parte do trabalho feita: a resposta parcial não conta como a da etapa.
            _ if parked.is_some() => (StageStatus::Failed, Some("todas as contas atingiram o limite.".into())),
            Ok(text) if role == Role::Designer && parse_design_url(&text).is_none() => (
                StageStatus::Failed,
                Some(format!("o design não foi publicado: a resposta não trouxe a linha `DESIGN: <link do artifact>`.\n\n{text}")),
            ),
            Ok(text) => (finished_status(role, &text), Some(text)),
            Err(e) => (StageStatus::Failed, Some(e.0.clone())),
        };
        stage.finished_at = Some(self.clock.now());
        self.pipelines.save_stage(&stage)?;
        if continuing.is_some() && matches!(stage.status, StageStatus::Done | StageStatus::Returned) {
            self.settings.set_text(&parked_key, "")?;
        }
        // Só uma revisão que terminou conta como vista: a que falhou ou foi cancelada roda de novo com o mesmo diff.
        if let Some(tree) = reviewed.filter(|_| matches!(stage.status, StageStatus::Done | StageStatus::Returned)) {
            self.settings.set_text(&format!("{REVIEWED_PREFIX}{}", run.id), &tree)?;
        }
        // O gasto da etapa é o da conversa agora: o que você conversar nela depois não conta para a execução.
        let spent = self.conversations.usage(&conversation_id)?.since(&spent_before);
        if spent.total() > 0 {
            self.pipelines.set_stage_usage(&stage.id, &spent)?;
        }
        // Sem task para o pedido, o Relator cria uma pelo modelo do projeto: ela passa a ser a da execução.
        if role == Role::Reporter && run.jira_key.is_none() && run.create_jira && stage.status == StageStatus::Done
            && let Some((key, url)) = stage.output.as_deref().and_then(created_task)
        {
            run.jira_url = url.or_else(|| self.link_for(run.jira_template.as_deref(), &key));
            run.jira_key = Some(key);
        }
        if stage.status == StageStatus::Failed {
            // Parou porque todas as contas atingiram o limite: a execução espera uma voltar e retoma sozinha.
            let note = match parked {
                Some(parked) => {
                    self.settings.set_text(&format!("{RESUME_PREFIX}{}", run.id), &parked.resets_at.unwrap_or(0).to_string())?;
                    // O trabalho feito ficou na sessão da conversa: a retomada continua dela. A continuação
                    // que parou de novo antes de fazer mais nada ainda tem o trabalho da primeira tentativa.
                    if (parked.continuing || continuing.is_some()) && self.conversations.get(&conversation_id)?.is_some_and(|c| c.cli_session_id.is_some()) {
                        self.settings.set_text(&parked_key, &conversation_id)?;
                    }
                    format!("{}: todas as contas atingiram o limite. A esteira continua sozinha quando uma conta voltar.", role.label())
                }
                None => format!("{} não terminou: {}", role.label(), stage.output.clone().unwrap_or_default()),
            };
            return self.finish(run, RunStatus::Failed, Some(note));
        }
        self.touch(run)
    }

    /// Diff de tudo que mudou na pasta de trabalho, para o Revisor; `None` sem git.
    fn diff(&self, workdir: &str) -> Option<String> {
        let status = self.vcs.status(workdir);
        if !status.is_repo || status.files.is_empty() {
            return None;
        }
        // Tudo que é versionado sai num diff só; arquivos novos (ainda fora do git), um a um.
        let mut out = self.vcs.diff(workdir, ".").unwrap_or_default();
        // Arquivo novo sai só com as linhas: o cabeçalho diz ao Revisor de que arquivo elas são.
        for file in status.files.iter().filter(|f| f.status == "?") {
            if is_generated(&file.path) {
                out.push_str(&format!("\ndiff --git a/{0} b/{0}\n(arquivo novo gerado)\n", file.path));
            } else if let Ok(diff) = self.vcs.diff(workdir, &file.path) {
                out.push_str(&format!("\ndiff --git a/{0} b/{0}\nnew file\n", file.path));
                out.push_str(&diff);
            }
        }
        (!out.trim().is_empty()).then(|| clip_diff(&out))
    }

    /// Abre a parada da sua aprovação: do plano (a entrada é o plano) ou do design (a resposta do
    /// Designer, com a especificação e o link do artifact).
    fn ask_approval(&self, run: &mut PipelineRun, stages: &[StageRun], role: Role) -> AppResult<()> {
        let ctx = context_for(stages);
        let input = if role == Role::DesignApproval { ctx.design } else { ctx.plan };
        let stage = StageRun {
            id: self.ids.new_id(),
            run_id: run.id.clone(),
            role,
            round: rounds(stages),
            status: StageStatus::Running,
            conversation_id: String::new(),
            input: input.unwrap_or_default(),
            output: None,
            started_at: self.clock.now(),
            finished_at: None,
        };
        self.pipelines.save_stage(&stage)?;
        run.status = RunStatus::AwaitingApproval;
        self.touch(run)
    }

    /// Abre a parada da escolha com os achados do último code review. Sem a lista na resposta,
    /// a entrada fica vazia: o usuário lê o texto do code review e escreve o que quer corrigir.
    fn ask_choice(&self, run: &mut PipelineRun, stages: &[StageRun]) -> AppResult<()> {
        let review = stages.iter().rev().find(|s| s.role == Role::CodeReview && s.status == StageStatus::Done);
        let findings = review.and_then(|s| s.output.as_deref()).and_then(parse_findings);
        let stage = StageRun {
            id: self.ids.new_id(),
            run_id: run.id.clone(),
            role: Role::ReviewChoice,
            round: rounds(stages),
            status: StageStatus::Running,
            conversation_id: String::new(),
            input: findings.map(|f| serde_json::to_string(&f).unwrap_or_default()).unwrap_or_default(),
            output: None,
            started_at: self.clock.now(),
            finished_at: None,
        };
        self.pipelines.save_stage(&stage)?;
        run.status = RunStatus::AwaitingChoice;
        self.touch(run)
    }

    /// Escolha do usuário sobre o code review: os achados a corrigir (com o caminho decidido
    /// nos que têm mais de um) e uma observação livre. Sem nada escolhido, a esteira segue para
    /// o Relator; com algo, o Implementador corrige e o Revisor e o Testador conferem.
    /// A execução volta a andar e precisa de `advance`.
    pub fn decide_review(&self, run_id: &str, picks: &[ReviewPick], note: Option<&str>) -> AppResult<()> {
        let mut run = self.get(run_id)?;
        if run.status != RunStatus::AwaitingChoice {
            return Err(AppError("Esta execução não está esperando a sua escolha.".into()));
        }
        let mut stage = self
            .pipelines
            .stages(run_id)?
            .into_iter()
            .rev()
            .find(|s| s.role == Role::ReviewChoice && s.status == StageStatus::Running)
            .ok_or_else(|| AppError("Não há code review esperando a sua escolha.".into()))?;
        let findings: Vec<Finding> = serde_json::from_str(&stage.input).unwrap_or_default();
        (stage.status, stage.output) = match fix_request(&findings, picks, note).map_err(AppError)? {
            Some(request) => (StageStatus::Returned, Some(request)),
            None => (StageStatus::Done, Some("Nenhuma correção escolhida.".into())),
        };
        stage.finished_at = Some(self.clock.now());
        self.pipelines.save_stage(&stage)?;
        run.status = RunStatus::Running;
        self.touch(&mut run)
    }

    /// Resposta do usuário ao plano ou ao design que espera aprovação: aprovar (sem `feedback`) ou
    /// pedir ajustes. A execução volta a andar e precisa de `advance`.
    pub fn decide_plan(&self, run_id: &str, feedback: Option<&str>) -> AppResult<()> {
        let mut run = self.get(run_id)?;
        if run.status != RunStatus::AwaitingApproval {
            return Err(AppError("Esta execução não está esperando aprovação.".into()));
        }
        let mut stage = self
            .pipelines
            .stages(run_id)?
            .into_iter()
            .rev()
            .find(|s| matches!(s.role, Role::Approval | Role::DesignApproval) && s.status == StageStatus::Running)
            .ok_or_else(|| AppError("Não há plano nem design esperando aprovação.".into()))?;
        let feedback = feedback.map(str::trim).filter(|f| !f.is_empty());
        let approved = if stage.role == Role::DesignApproval { "Design aprovado." } else { "Plano aprovado." };
        (stage.status, stage.output) = match feedback {
            Some(text) => (StageStatus::Returned, Some(text.to_owned())),
            None => (StageStatus::Done, Some(approved.into())),
        };
        stage.finished_at = Some(self.clock.now());
        self.pipelines.save_stage(&stage)?;
        run.status = RunStatus::Running;
        self.touch(&mut run)
    }

    /// Para a execução. A etapa em andamento é interrompida.
    pub fn cancel(&self, run_id: &str, runner: &dyn StageRunner) -> AppResult<()> {
        let mut run = self.get(run_id)?;
        if run.status.is_finished() {
            return Ok(());
        }
        let stages = self.pipelines.stages(run_id)?;
        let running = stages.into_iter().filter(|s| s.status == StageStatus::Running);
        // Com quem conduz, o pedido fica marcado no mesmo passo em que se vê a condução:
        // se ela sair logo depois, `advance` encontra o pedido e cancela.
        let conducted = {
            let active = lock(&self.active);
            let conducted = active.contains(run_id);
            if conducted {
                lock(&self.cancelled).insert(run_id.to_owned());
            }
            conducted
        };
        for mut stage in running {
            if !stage.role.is_bot() || !conducted {
                stage.status = StageStatus::Cancelled;
                stage.finished_at = Some(self.clock.now());
                self.pipelines.save_stage(&stage)?;
            } else {
                runner.cancel(&stage.conversation_id);
            }
        }
        if conducted && run.status == RunStatus::Running {
            // Quem conduz encerra a execução ao ver o pedido.
            lock(&self.cancelled).insert(run_id.to_owned());
            return Ok(());
        }
        self.finish(&mut run, RunStatus::Cancelled, Some("Cancelada por você.".into()))
    }

    /// Retoma uma execução que falhou: a etapa que falhou roda de novo.
    pub fn retry(&self, run_id: &str) -> AppResult<()> {
        let mut run = self.get(run_id)?;
        if !matches!(run.status, RunStatus::Failed | RunStatus::Cancelled) {
            return Err(AppError("Só dá para retomar uma execução que falhou ou foi cancelada.".into()));
        }
        let mut stages = self.pipelines.stages(run_id)?;
        // Parou no limite de voltas: retomar zera a contagem e devolve o trabalho ao Implementador.
        // A marca só é gravada depois de conferir que a execução pode seguir.
        let resume = hit_round_limit(&stages).then(|| {
            let now = self.clock.now();
            StageRun {
                id: self.ids.new_id(),
                run_id: run.id.clone(),
                role: Role::Resume,
                round: 0,
                status: StageStatus::Done,
                conversation_id: String::new(),
                input: String::new(),
                output: Some(format!("Você retomou depois de {MAX_ROUNDS} voltas; a contagem recomeça.")),
                started_at: now,
                finished_at: Some(now),
            }
        });
        stages.extend(resume.clone());
        if matches!(next_step(&stages, &run.skipped), Next::Finish(..)) {
            return Err(AppError("Esta execução já chegou ao fim da sequência; comece uma nova.".into()));
        }
        if let Some(stage) = &resume {
            self.pipelines.save_stage(stage)?;
            run.rounds = 0;
        }
        let spent = spent_seconds(&stages, self.clock.now());
        if spent >= run.budget_minutes * 60 {
            // Uma etapa pode passar bem do limite: a folga conta a partir do que já foi gasto.
            run.budget_minutes = (spent + 59) / 60 + EXTRA_BUDGET_MINUTES;
        }
        lock(&self.cancelled).remove(run_id);
        self.stop_waiting(run_id)?;
        run.status = RunStatus::Running;
        run.note = None;
        self.touch(&mut run)
    }

    /// Quando a primeira conta deve voltar (0 sem previsão), se a execução espera uma para retomar.
    fn waiting_since(&self, run_id: &str) -> Option<i64> {
        self.settings.text(&format!("{RESUME_PREFIX}{run_id}")).and_then(|t| t.parse().ok())
    }

    /// Execuções paradas no limite de todas as contas, para retomar quando uma voltar.
    pub fn waiting_for_account(&self) -> AppResult<Vec<String>> {
        Ok(self
            .pipelines
            .runs()?
            .into_iter()
            .filter(|r| r.status == RunStatus::Failed && self.waiting_since(&r.id).is_some())
            .map(|r| r.id)
            .collect())
    }

    /// A execução deixa de esperar conta: só volta se você retomar.
    pub fn stop_waiting(&self, run_id: &str) -> AppResult<()> {
        if self.waiting_since(run_id).is_none() {
            return Ok(());
        }
        self.settings.set_text(&format!("{RESUME_PREFIX}{run_id}"), "")?;
        if let Ok(run) = self.get(run_id) {
            self.events.pipeline_changed(&run);
        }
        Ok(())
    }

    /// Reabre uma execução concluída com um ajuste do usuário (algo que não funcionou ao
    /// testar): o Implementador corrige, o Revisor e o Testador conferem e o Relator comenta
    /// na mesma task do Jira, sem criar outra. A condução recomeça com `advance`.
    /// As imagens coladas no ajuste (prints do problema) vão ao Implementador junto com o texto.
    pub fn reopen(&self, run_id: &str, feedback: &str, images: &[Attachment]) -> AppResult<()> {
        let mut run = self.get(run_id)?;
        if run.status != RunStatus::Done {
            return Err(AppError("Só dá para reabrir uma execução concluída.".into()));
        }
        if run.delivered.as_ref().is_some_and(|d| d.worktree_removed) {
            return Err(AppError("O resultado já foi para a main e a cópia isolada foi apagada: comece uma execução nova.".into()));
        }
        let feedback = match feedback.trim() {
            "" if images.is_empty() => return Err(AppError("Descreva o que precisa mudar.".into())),
            // Só o Implementador recebe os prints: quem vem depois precisa saber que o ajuste veio só neles.
            "" => "(só prints do problema, sem texto; o Implementador os recebeu e descreve o que corrigiu)",
            text => text,
        };
        check_images(images)?;
        let stages = self.pipelines.stages(run_id)?;
        let now = self.clock.now();
        let stage = StageRun {
            id: self.ids.new_id(),
            run_id: run.id.clone(),
            role: Role::Feedback,
            round: 0,
            status: StageStatus::Done,
            conversation_id: String::new(),
            input: String::new(),
            output: Some(feedback.to_owned()),
            started_at: now,
            finished_at: Some(now),
        };
        // As imagens antes da etapa: um ajuste gravado sem os prints seguiria sem eles.
        self.pipelines.save_images(&feedback_images_key(run_id, &stage.id), images)?;
        self.pipelines.save_stage(&stage)?;
        // O ajuste ganha tempo próprio: a folga conta a partir do que já foi gasto, para que o
        // orçamento não acabe no meio do ciclo (ex.: depois do Implementador, antes do Revisor).
        let spent = spent_seconds(&stages, now);
        run.budget_minutes = run.budget_minutes.max((spent + 59) / 60 + EXTRA_BUDGET_MINUTES);
        lock(&self.cancelled).remove(run_id);
        run.status = RunStatus::Running;
        run.rounds = 0;
        run.note = None;
        // O ajuste é um resultado novo, a entregar de novo.
        run.delivered = None;
        self.touch(&mut run)
    }

    /// Entrega o resultado no repositório do jeito que você escolheu: commit na main, num ramo
    /// próprio ou num pull request (com ou sem o merge na main). Quem roda os comandos é o app,
    /// não um bot. Uma tentativa que parou no meio (ex.: o push falhou) pode ser repetida: o que
    /// já foi feito não se repete.
    pub fn deliver(&self, run_id: &str, kind: Delivery, message: &str, push: bool) -> AppResult<PipelineRun> {
        let mut run = self.get(run_id)?;
        if !run.mode.has_git() {
            return Err(AppError("Projeto sem git: não há commit a fazer.".into()));
        }
        if run.status != RunStatus::Done {
            return Err(AppError("A execução ainda não terminou.".into()));
        }
        if run.delivered.is_some() {
            return Err(AppError("O resultado desta execução já foi entregue.".into()));
        }
        let message = message.trim();
        if message.is_empty() {
            return Err(AppError("Escreva a mensagem do commit.".into()));
        }
        let folder = self
            .projects
            .get(&run.project_id)?
            .and_then(|p| p.folder)
            .map(|f| normalize_folder(&f))
            .ok_or_else(|| AppError("O projeto não tem mais pasta.".into()))?;
        let pr = kind.opens_pr();
        let remote = match push || pr {
            true => Some(self.vcs.remote(&run.workdir).ok_or_else(|| AppError("O repositório não tem remoto para onde enviar.".into()))?),
            false => None,
        };
        if pr && !self.vcs.gh_ready() {
            return Err(AppError("Para abrir o pull request, instale o GitHub CLI e entre nele (gh auth login).".into()));
        }
        let base = run
            .base_branch
            .clone()
            .or_else(|| self.vcs.current_branch(&folder))
            .ok_or_else(|| AppError("Não deu para saber o ramo principal do projeto.".into()))?;
        let on = |root: &str, branch: &str| self.vcs.current_branch(root).as_deref() == Some(branch);

        // Ramo que recebe o commit.
        let target = match (run.mode, kind) {
            (WorkMode::Worktree, _) => {
                if kind == Delivery::Main && !on(&folder, &base) {
                    return Err(AppError(format!("A pasta do projeto não está no ramo {base}: volte para ele e tente de novo.")));
                }
                run.branch.clone().ok_or_else(|| AppError("A cópia isolada não tem ramo.".into()))?
            }
            (_, Delivery::Main) => {
                if !on(&run.workdir, &base) {
                    return Err(AppError(format!("A pasta do projeto não está no ramo {base}: volte para ele e tente de novo.")));
                }
                base.clone()
            }
            // Direto na pasta: o ramo desta execução, se uma tentativa anterior já o criou; senão, um novo.
            _ => match run.branch.clone().filter(|b| on(&run.workdir, b)) {
                Some(branch) => branch,
                None => {
                    let slug = branch_slug(run.jira_key.as_deref(), &run.id);
                    let new = (1..)
                        .map(|n| if n == 1 { format!("lume/{slug}") } else { format!("lume/{slug}-{n}") })
                        .find(|b| !self.vcs.has_branch(&run.workdir, b))
                        .unwrap_or_default();
                    self.vcs.create_branch(&run.workdir, &new)?;
                    run.branch = Some(new.clone());
                    self.touch(&mut run)?;
                    new
                }
            },
        };
        self.commit_pending(&run, message)?;

        let now = self.clock.now();
        let delivered = |branch: &str, pushed: bool, pr_url: Option<String>, worktree_removed: bool| Delivered {
            kind,
            branch: branch.to_owned(),
            pushed,
            pr_url,
            worktree_removed,
            at: now,
        };
        match kind {
            Delivery::Main if run.mode == WorkMode::Worktree => {
                self.vcs.merge(&folder, &target)?;
                // Já está na main: daqui em diante, uma falha não desfaz a entrega.
                let removed = self.vcs.remove_worktree(&folder, &run.workdir, &target).is_ok();
                run.delivered = Some(delivered(&base, false, None, removed));
                self.touch(&mut run)?;
                if let Some(remote) = &remote {
                    self.vcs
                        .push(&folder, remote, &base)
                        .map_err(|e| AppError(format!("O resultado já está na {base} do seu computador, mas o push falhou: {}", e.0)))?;
                    run.delivered.as_mut().expect("entrega registrada").pushed = true;
                    self.touch(&mut run)?;
                }
            }
            Delivery::Main | Delivery::Branch => {
                if let Some(remote) = &remote {
                    self.vcs.push(&run.workdir, remote, &target)?;
                }
                run.delivered = Some(delivered(&target, remote.is_some(), None, false));
                self.touch(&mut run)?;
            }
            Delivery::PullRequest | Delivery::PullRequestMerge => {
                let remote = remote.expect("pull request tem remoto");
                self.vcs.push(&run.workdir, &remote, &target)?;
                // Entregue de novo depois de um ajuste: o pull request do ramo, se ainda aberto, recebe o push.
                // Juntado ou fechado no GitHub, abre outro.
                let watch = self.ci(run_id).filter(|w| w.branch == target && self.vcs.pr_open(&run.workdir, &w.pr_url));
                let url = match &watch {
                    Some(w) => w.pr_url.clone(),
                    None => {
                        let body = pr_body(&self.report(run_id)?, run.jira_url.as_deref());
                        self.vcs.open_pr(&run.workdir, &base, &target, message, &body)?
                    }
                };
                // O pull request está aberto: se o merge falhar, ele fica para você juntar no GitHub.
                run.delivered = Some(Delivered { kind: Delivery::PullRequest, ..delivered(&target, true, Some(url.clone()), false) });
                self.touch(&mut run)?;
                // O CI do pull request passa a ser acompanhado (de novo, a cada push).
                self.save_ci(run_id, &CiWatch::new(&url, &target, watch.map_or(0, |w| w.fixes), now))?;
                if kind == Delivery::PullRequestMerge {
                    self.vcs.merge_pr(&run.workdir, &url, &remote, &target).map_err(|e| {
                        AppError(format!("O pull request foi aberto, mas o merge foi recusado (junte pelo GitHub): {}", e.0))
                    })?;
                    // A main do computador recebe o merge, e o ramo da execução sai.
                    let removed = match run.mode {
                        WorkMode::Worktree => {
                            if on(&folder, &base) {
                                let _ = self.vcs.pull(&folder, &remote, &base);
                            }
                            self.vcs.remove_worktree(&folder, &run.workdir, &target).is_ok()
                        }
                        _ => {
                            if self.vcs.checkout(&folder, &base).is_ok() && self.vcs.pull(&folder, &remote, &base).is_ok() {
                                let _ = self.vcs.delete_branch(&folder, &target);
                            }
                            false
                        }
                    };
                    run.delivered = Some(delivered(&base, true, Some(url), removed));
                    self.touch(&mut run)?;
                    // Já está na main: não há mais pull request para acompanhar.
                    self.settings.set_text(&format!("{CI_PREFIX}{run_id}"), "")?;
                }
            }
        }
        Ok(run)
    }

    /// Relatório final do Relator, se houver.
    fn report(&self, run_id: &str) -> AppResult<String> {
        Ok(self
            .pipelines
            .stages(run_id)?
            .into_iter()
            .rev()
            .find(|s| s.role == Role::Reporter && s.status == StageStatus::Done)
            .and_then(|s| s.output)
            .unwrap_or_default())
    }

    /// Commit do que está pendente na pasta de trabalho. Sem nada pendente, só segue se uma
    /// tentativa anterior já fez o commit (há commits desde o início da execução).
    fn commit_pending(&self, run: &PipelineRun, message: &str) -> AppResult<()> {
        if !self.vcs.status(&run.workdir).files.is_empty() {
            return self.vcs.commit(&run.workdir, message);
        }
        let committed = run.base_commit.as_deref().is_some_and(|c| self.vcs.commits_since(&run.workdir, c) > 0);
        if committed { Ok(()) } else { Err(AppError("Não há alterações para entregar.".into())) }
    }

    /// Apaga o registro de uma execução terminada (a pasta de trabalho fica).
    pub fn delete(&self, run_id: &str) -> AppResult<()> {
        let run = self.get(run_id)?;
        if !run.status.is_finished() {
            return Err(AppError("Cancele a execução antes de apagá-la.".into()));
        }
        self.pipelines.delete_run(run_id)?;
        // A foto da última revisão e a marca da cópia só servem à execução: apagada ela, não ficam para trás.
        self.settings.set_flag(&format!("{WORKTREE_READY_PREFIX}{run_id}"), false)?;
        self.settings.set_text(&format!("{RESUME_PREFIX}{run_id}"), "")?;
        self.settings.set_text(&format!("{PARKED_STAGE_PREFIX}{run_id}"), "")?;
        self.settings.set_text(&format!("{CI_PREFIX}{run_id}"), "")?;
        self.settings.set_text(&format!("{REVIEWED_PREFIX}{run_id}"), "")
    }

    /// Ao abrir o app: etapas que estavam rodando quando ele fechou não terminam mais.
    /// As execuções delas ficam como falhas, para o usuário retomar.
    pub fn recover(&self) -> AppResult<()> {
        for mut run in self.pipelines.runs()?.into_iter().filter(|r| r.status == RunStatus::Running) {
            for mut stage in self.pipelines.stages(&run.id)?.into_iter().filter(|s| s.status == StageStatus::Running) {
                stage.status = StageStatus::Failed;
                stage.output = Some("O app foi fechado durante a etapa.".into());
                // O tempo com o app fechado não é trabalho dos bots: a etapa acaba na última mensagem gravada.
                let last_activity = self.conversations.messages(&stage.conversation_id).ok().and_then(|m| m.last().map(|m| m.created_at));
                stage.finished_at = Some(last_activity.unwrap_or(stage.started_at).max(stage.started_at));
                self.pipelines.save_stage(&stage)?;
                // A etapa não chegou a desligar as marcas dela: conversar com o bot volta a ter tudo.
                self.clear_stage_marks(&stage.conversation_id)?;
            }
            self.finish(&mut run, RunStatus::Failed, Some("O app foi fechado durante a execução; retome quando quiser.".into()))?;
        }
        Ok(())
    }

    /// Desliga as marcas que valem só durante a etapa (ferramentas do papel, sem conectores da conta).
    fn clear_stage_marks(&self, conversation_id: &str) -> AppResult<()> {
        self.settings.set_flag(&format!("{NO_ACCOUNT_CONNECTORS_PREFIX}{conversation_id}"), false)?;
        self.settings.set_flag(&format!("{ARTIFACTS_PREFIX}{conversation_id}"), false)?;
        self.settings.set_text(&format!("{PIPELINE_STAGE_PREFIX}{conversation_id}"), "")
    }

    fn finish(&self, run: &mut PipelineRun, status: RunStatus, note: Option<String>) -> AppResult<()> {
        lock(&self.cancelled).remove(&run.id);
        run.status = status;
        run.note = note;
        self.touch(run)?;
        match status {
            RunStatus::Done => self.push_ci_fix(run),
            // Cancelada no meio da correção do CI: o app não vai mais mandar nada ao pull request.
            RunStatus::Cancelled => {
                if let Some(mut watch) = self.ci(&run.id).filter(|w| w.status == CiStatus::Fixing) {
                    watch.status = CiStatus::Stopped;
                    watch.note = Some("A correção do CI foi cancelada: confira o pull request.".into());
                    let _ = self.save_ci(&run.id, &watch);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn ci(&self, run_id: &str) -> Option<CiWatch> {
        self.settings.text(&format!("{CI_PREFIX}{run_id}")).and_then(|t| serde_json::from_str(&t).ok())
    }

    fn save_ci(&self, run_id: &str, watch: &CiWatch) -> AppResult<()> {
        let text = serde_json::to_string(watch).map_err(|e| AppError(e.to_string()))?;
        self.settings.set_text(&format!("{CI_PREFIX}{run_id}"), &text)
    }

    /// Para de acompanhar o CI do pull request da execução.
    pub fn stop_ci(&self, run_id: &str) -> AppResult<()> {
        let Some(mut watch) = self.ci(run_id) else { return Ok(()) };
        watch.status = CiStatus::Stopped;
        watch.note = Some("Você parou de acompanhar o CI.".into());
        self.save_ci(run_id, &watch)?;
        self.events.pipeline_changed(&self.get(run_id)?);
        Ok(())
    }

    /// A correção do CI terminou: o app faz o commit e o push no ramo do pull request, que volta a ser acompanhado.
    fn push_ci_fix(&self, run: &mut PipelineRun) {
        let Some(mut watch) = self.ci(&run.id).filter(|w| w.status == CiStatus::Fixing) else { return };
        // Sem nada novo, o push não faz o GitHub rodar os checks de novo: a mesma falha voltaria.
        if self.vcs.status(&run.workdir).files.is_empty() {
            watch.status = CiStatus::Failed;
            watch.note = Some("A correção não mudou nenhum arquivo, então o CI não rodaria de novo: confira o pull request.".into());
            let _ = self.save_ci(&run.id, &watch);
            self.events.notify(&format!("ci:{}", run.id), "CI: a correção não mudou nada", &run.title);
            self.events.pipeline_changed(run);
            return;
        }
        let message = self
            .pipelines
            .stages(&run.id)
            .ok()
            // Só o Relator desta correção (depois do último ajuste): o de antes descreve a entrega original.
            .and_then(|stages| {
                stages
                    .iter()
                    .rev()
                    .take_while(|s| s.role != Role::Feedback)
                    .find(|s| s.role == Role::Reporter && s.status == StageStatus::Done)
                    .and_then(|s| s.output.as_deref().and_then(suggested_commit))
            })
            .unwrap_or_else(|| CI_FIX_MESSAGE.into());
        match self.deliver(&run.id, Delivery::PullRequest, &message, true) {
            Ok(updated) => *run = updated,
            Err(e) => {
                watch.status = CiStatus::Failed;
                watch.note = Some(format!("A correção ficou pronta, mas não foi enviada ao pull request: {}. Entregue pela tela.", e.0));
                let _ = self.save_ci(&run.id, &watch);
                self.events.notify(&format!("ci:{}", run.id), "CI: correção não enviada", &run.title);
                self.events.pipeline_changed(run);
            }
        }
    }

    /// Consulta o CI dos pull requests acompanhados que estão na vez. Falhando, reabre a execução com o
    /// log da falha (até `MAX_CI_FIXES` vezes); devolve as execuções reabertas, para conduzir.
    pub fn check_ci(&self) -> AppResult<Vec<String>> {
        let now = self.clock.now();
        let mut reopened = vec![];
        for run in self.pipelines.runs()? {
            // Só depois de entregue: reaberta por você, o pull request ainda não tem o que mudou.
            if run.status != RunStatus::Done || run.delivered.is_none() {
                continue;
            }
            let Some(mut watch) = self.ci(&run.id).filter(|w| w.due(now)) else { continue };
            let before = watch.clone();
            watch.checked_at = now;
            let waited = now - watch.since;
            let key = format!("ci:{}", run.id);
            match self.vcs.pr_checks(&run.workdir, &watch.pr_url).map(|c| verdict(&c)) {
                Err(e) => watch.note = Some(e.0),
                Ok(Verdict::NoChecks) if waited >= NO_CHECKS_GRACE_SECONDS => {
                    watch.status = CiStatus::NoChecks;
                    watch.note = Some("O repositório não rodou nenhum check neste pull request.".into());
                }
                Ok(Verdict::NoChecks | Verdict::Pending) => watch.note = None,
                Ok(Verdict::Passed) => {
                    watch.status = CiStatus::Passed;
                    watch.failed.clear();
                    watch.note = None;
                    self.events.notify(&key, "CI passou no pull request", &run.title);
                }
                Ok(Verdict::Failed(failed)) => {
                    watch.failed = failed.iter().map(|c| c.name.clone()).collect();
                    if watch.fixes >= MAX_CI_FIXES {
                        watch.status = CiStatus::Failed;
                        watch.note = Some(format!("A esteira já tentou corrigir {MAX_CI_FIXES} vezes: confira o pull request."));
                        self.events.notify(&key, "CI falhou de novo no pull request", &run.title);
                    } else {
                        let logs: Vec<_> = failed
                            .into_iter()
                            .map(|c| {
                                let log = c.link.as_deref().and_then(job_id).and_then(|id| self.vcs.failed_log(&run.workdir, &id));
                                (c, log)
                            })
                            .collect();
                        match self.reopen(&run.id, &ci_feedback(&watch.pr_url, &logs), &[]) {
                            Ok(()) => {
                                watch.status = CiStatus::Fixing;
                                watch.fixes += 1;
                                watch.note = None;
                                reopened.push(run.id.clone());
                                self.events.notify(&key, "CI falhou: a esteira está corrigindo", &run.title);
                            }
                            Err(e) => {
                                watch.status = CiStatus::Failed;
                                watch.note = Some(format!("Não deu para reabrir a execução: {}", e.0));
                            }
                        }
                    }
                }
            }
            if watch.status == CiStatus::Watching && waited >= CI_TIMEOUT_SECONDS {
                watch.status = CiStatus::Stopped;
                watch.note = Some("Os checks não terminaram em 6 horas: o app parou de acompanhar.".into());
            }
            // Mudou enquanto o gh respondia (ex.: você parou de acompanhar, ou entregou de novo): vale a mudança.
            if self.ci(&run.id).as_ref() != Some(&before) {
                continue;
            }
            // Um erro aqui (ex.: a execução foi apagada no meio) não deixa as outras sem consulta.
            if self.save_ci(&run.id, &watch).is_ok()
                && let Ok(run) = self.get(&run.id)
            {
                self.events.pipeline_changed(&run);
            }
        }
        Ok(reopened)
    }

    fn touch(&self, run: &mut PipelineRun) -> AppResult<()> {
        run.updated_at = self.clock.now();
        self.pipelines.save_run(run)?;
        self.events.pipeline_changed(run);
        Ok(())
    }

    fn get(&self, id: &str) -> AppResult<PipelineRun> {
        self.pipelines.run(id)?.ok_or_else(|| AppError("Execução não encontrada.".into()))
    }
}

/// Recusa imagens além do limite de quantidade ou de tamanho.
fn check_images(images: &[Attachment]) -> AppResult<()> {
    if images.len() > MAX_IMAGES {
        return Err(AppError(format!("Cole no máximo {MAX_IMAGES} imagens.")));
    }
    // Base64: 4 caracteres para cada 3 bytes.
    if images.iter().any(|i| i.data.len() / 4 * 3 > MAX_IMAGE_BYTES) {
        return Err(AppError(format!("Cada imagem pode ter até {} MB.", MAX_IMAGE_BYTES / (1024 * 1024))));
    }
    Ok(())
}

/// Onde ficam as imagens de um ajuste: junto das da execução, com o id do ajuste depois da barra
/// (apagar a execução apaga as duas).
pub fn feedback_images_key(run_id: &str, feedback_stage_id: &str) -> String {
    format!("{run_id}/{feedback_stage_id}")
}

/// O último ajuste do usuário, se o Implementador ainda não terminou uma passagem depois dele
/// (a que falhou ou foi cancelada não conta: ao retomar, os prints vão de novo).
fn feedback_awaiting_implementer(role: Role, stages: &[StageRun]) -> Option<&str> {
    if role != Role::Implementer {
        return None;
    }
    let at = stages.iter().rposition(|s| s.role == Role::Feedback)?;
    let finished = |s: &StageRun| s.role == Role::Implementer && !matches!(s.status, StageStatus::Failed | StageStatus::Cancelled);
    (!stages[at + 1..].iter().any(finished)).then(|| stages[at].id.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::fakes::*;
    use crate::domain::project::Project;
    use async_trait::async_trait;

    /// Bots de mentira: cada papel responde conforme a lista, na ordem das chamadas.
    struct Bots {
        answers: Mutex<Vec<AppResult<String>>>,
        prompts: Mutex<Vec<String>>,
        /// Imagens recebidas por chamada.
        images: Mutex<Vec<usize>>,
        /// Onde cada resposta registra que gastou 10 tokens na conversa da etapa, como o turno real faria.
        spends_on: Option<Arc<crate::infrastructure::sqlite::SqliteStore>>,
        /// Por chamada (com `spends_on`): a etapa rodou sem os conectores da conta.
        connectors_off: Mutex<Vec<bool>>,
        /// Toda chamada para no limite de todas as contas, como o turno real faria.
        parks_on: Option<Arc<ParkedTurns>>,
        /// Só a primeira chamada para no limite de todas as contas; o `bool` diz se já havia trabalho feito.
        parks_once: Mutex<Option<(Arc<ParkedTurns>, bool)>>,
    }

    impl Bots {
        fn new(answers: Vec<AppResult<&str>>) -> Bots {
            let answers = answers.into_iter().rev().map(|a| a.map(str::to_owned)).collect();
            Bots { answers: Mutex::new(answers), prompts: Mutex::default(), images: Mutex::default(), spends_on: None, connectors_off: Mutex::default(), parks_on: None, parks_once: Mutex::default() }
        }

        fn spending(answers: Vec<AppResult<&str>>, world: &World) -> Bots {
            Bots { spends_on: Some(world.store.clone()), ..Bots::new(answers) }
        }
    }

    #[async_trait]
    impl StageRunner for Bots {
        async fn run(&self, conversation_id: &str, prompt: &str, images: Vec<Attachment>) -> AppResult<String> {
            if let Some(store) = &self.spends_on {
                store.add_usage(conversation_id, None, &TokenUsage { input: 10, cost_usd: Some(0.1), ..Default::default() }).unwrap();
                self.connectors_off.lock().unwrap().push(store.flag(&format!("{NO_ACCOUNT_CONNECTORS_PREFIX}{conversation_id}"), false));
                // Como o turno real, a primeira resposta abre a sessão no provedor, que a próxima etapa do papel continua.
                store.update(conversation_id, None, Some(&format!("sessao-{conversation_id}")), None).unwrap();
            }
            if let Some((parked, continuing)) = self.parks_once.lock().unwrap().take() {
                parked.park(conversation_id, crate::application::parked::Parked { resets_at: Some(5000), continuing, stage: true, message_id: None, unattended: false }).unwrap();
                return Err(AppError("a etapa terminou sem resposta".into()));
            }
            if let Some(parked) = &self.parks_on {
                parked.park(conversation_id, crate::application::parked::Parked { resets_at: Some(5000), continuing: false, stage: true, message_id: None, unattended: false }).unwrap();
                return Err(AppError("a etapa terminou sem resposta".into()));
            }
            self.prompts.lock().unwrap().push(prompt.to_owned());
            self.images.lock().unwrap().push(images.len());
            self.answers.lock().unwrap().pop().unwrap_or_else(|| Err(AppError("sem resposta".into())))
        }
        fn cancel(&self, _conversation_id: &str) {}
    }

    /// Projeto em /dev/loja: com git e cópia isolada (`true`) ou sem git (`false`).
    fn setup(git: bool) -> (World, ManagePipelines, Arc<FakeVcs>) {
        setup_with(true, FakeVcs { no_git: !git, ..Default::default() })
    }

    fn setup_with(isolate: bool, vcs: FakeVcs) -> (World, ManagePipelines, Arc<FakeVcs>) {
        let world = World::with_accounts(vec![]);
        let project = Project {
            id: "p1".into(),
            name: "Loja".into(),
            instructions: String::new(),
            folder: Some("/dev/loja".into()),
            isolate,
        };
        ProjectRepository::save(&*world.store, &project).unwrap();
        let vcs = Arc::new(vcs);
        let uc = ManagePipelines {
            pipelines: world.store.clone(),
            agents: world.store.clone(),
            settings: world.store.clone(),
            catalog: Arc::new(FakeCatalog),
            accounts: world.store.clone(),
            projects: world.store.clone(),
            conversations: world.store.clone(),
            vcs: vcs.clone(),
            events: world.events.clone(),
            ids: Arc::new(SequentialIds::default()),
            clock: Arc::new(FixedClock(1000)),
            active: Mutex::default(),
            cancelled: Mutex::default(),
            reserving: Mutex::default(),
            parked: Arc::new(ParkedTurns::new(world.store.clone())),
        };
        (world, uc, vcs)
    }

    #[tokio::test]
    async fn models_are_listed_with_the_profile_of_a_logged_in_account_of_the_service() {
        use crate::domain::account::Identity;
        let (world, uc, _) = setup(true);
        let label = |models: Vec<ModelOption>| models[0].label.clone();
        assert_eq!(label(uc.cli_models(Provider::Claude).await.unwrap()), "computador", "sem conta, o login do computador");

        for (id, provider) in [("fora", Provider::Claude), ("gpt", Provider::ChatGpt), ("ok", Provider::Claude)] {
            AccountRepository::insert(&*world.store, id, id, provider, &Identity::default(), Some(&format!("/contas/{id}"))).unwrap();
            world.store.set_auth(id, id != "fora").unwrap();
        }
        assert_eq!(label(uc.cli_models(Provider::Claude).await.unwrap()), "/contas/ok");
    }

    #[test]
    fn final_answer_is_the_last_assistant_message_after_the_prompt() {
        let msg = |role: &str, content: &str| Message { id: 0, role: role.into(), content: content.into(), account_id: None, meta: None, created_at: 0 };
        let turn = [msg("assistant", "antigo"), msg("user", "faça"), msg("assistant", "lendo"), msg("tool", "{}"), msg("assistant", "pronto")];
        assert_eq!(final_answer(&turn).unwrap(), "pronto");
        assert!(final_answer(&[msg("assistant", "antigo"), msg("user", "faça"), msg("notice", "limite")]).is_err());
    }

    fn input(jira: Option<&str>) -> StartInput {
        StartInput { project_id: "p1".into(), jira_key: jira.map(Into::into), jira_site: None, title: String::new(), request: String::new(), budget_minutes: None, images: vec![], design: false, create_jira: true }
    }

    fn roles(uc: &ManagePipelines, id: &str) -> Vec<(&'static str, &'static str)> {
        uc.detail(id).unwrap().stages.iter().map(|s| (s.role.key(), s.status.key())).collect()
    }

    #[tokio::test]
    async fn design_is_approved_before_the_plan() {
        let (world, uc, _) = setup(true);
        let run = uc.start(StartInput { design: true, ..input(Some("loja-8")) }).unwrap();
        assert!(run.design && !run.skipped.contains(&Role::Designer));
        let url = "https://claude.ai/artifact/AbC123xyz";
        let design = format!("Tela nova.\nDESIGN: {url}");
        let bots = Bots::new(vec![Ok("VEREDITO: CLARO"), Ok(&design)]);
        uc.advance(&run.id, &bots).await.unwrap();
        let detail = uc.detail(&run.id).unwrap();
        assert_eq!(detail.run.status, RunStatus::AwaitingApproval);
        assert_eq!(roles(&uc, &run.id), [("triage", "done"), ("designer", "done"), ("design_approval", "running")]);
        assert_eq!(detail.stages[2].input, design, "a parada mostra a especificação e o link");
        let designer_conv = world.conversation(&detail.stages[1].conversation_id);
        assert!(designer_conv.allowed_tools.iter().any(|t| t == ARTIFACT_TOOL), "o Designer pode publicar no Claude Design");
        assert!(!world.store.flag(&format!("{ARTIFACTS_PREFIX}{}", designer_conv.id), false), "a ferramenta é exigida só durante a etapa");
        assert!(bots.prompts.lock().unwrap()[1].contains("intent \"design\""));

        // Ajuste pedido: o Designer refaz com o pedido e o link anterior.
        uc.decide_plan(&run.id, Some("botão maior")).unwrap();
        let bots = Bots::new(vec![Ok(&design)]);
        uc.advance(&run.id, &bots).await.unwrap();
        assert!(bots.prompts.lock().unwrap()[0].contains("botão maior"));
        uc.decide_plan(&run.id, None).unwrap();
        assert_eq!(uc.detail(&run.id).unwrap().stages[4].output.as_deref(), Some("Design aprovado."));

        // Aprovado: o Planejador recebe o design e pode lê-lo.
        let bots = Bots::new(vec![Ok("## Plano")]);
        uc.advance(&run.id, &bots).await.unwrap();
        assert!(bots.prompts.lock().unwrap()[0].contains("<design_aprovado>"));
        let detail = uc.detail(&run.id).unwrap();
        let planner_conv = world.conversation(&detail.stages[5].conversation_id);
        assert!(!planner_conv.allowed_tools.iter().any(|t| t == ARTIFACT_TOOL), "o Planejador só lê a especificação");
        assert!(!world.store.flag(&format!("{ARTIFACTS_PREFIX}{}", planner_conv.id), false));
        assert_eq!(detail.stages.last().unwrap().role, Role::Approval, "depois, a aprovação do plano de sempre");
    }

    #[tokio::test]
    async fn designer_without_a_published_link_stops_the_run() {
        let (_, uc, _) = setup(true);
        let run = uc.start(StartInput { design: true, ..input(Some("loja-8")) }).unwrap();
        let bots = Bots::new(vec![Ok("VEREDITO: CLARO"), Ok("Não consegui publicar.")]);
        uc.advance(&run.id, &bots).await.unwrap();
        let detail = uc.detail(&run.id).unwrap();
        assert_eq!(detail.run.status, RunStatus::Failed);
        assert!(detail.run.note.unwrap().contains("DESIGN:"));
    }

    #[tokio::test]
    async fn account_connectors_load_only_in_the_stages_that_use_jira() {
        let (world, uc, _) = setup(true);
        let run = uc.start(input(Some("loja-7"))).unwrap();
        let bots = Bots::spending(vec![Ok("VEREDITO: CLARO"), Ok("plano")], &world);
        uc.advance(&run.id, &bots).await.unwrap();
        uc.decide_plan(&run.id, None).unwrap();
        let rest = Bots::spending(
            vec![Ok("fiz"), Ok("VEREDITO: APROVADO"), Ok("VEREDITO: APROVADO"), Ok("```json\n[]\n```"), Ok("Escrevi a Solução\nCOMMIT: x")],
            &world,
        );
        uc.advance(&run.id, &rest).await.unwrap();
        let off: Vec<bool> = [bots.connectors_off.into_inner().unwrap(), rest.connectors_off.into_inner().unwrap()].concat();
        // Triagem (lê a task), Planejador (a Triagem já leu), Implementador, Revisor, Testador, Code review, Relator.
        assert_eq!(off, [false, true, true, true, true, true, false]);
        let detail = uc.detail(&run.id).unwrap();
        assert!(
            detail.stages.iter().all(|s| !world.store.flag(&format!("{NO_ACCOUNT_CONNECTORS_PREFIX}{}", s.conversation_id), false)),
            "terminada a etapa, conversar com o bot traz os conectores de volta"
        );
        // Sem task do Jira, nem a Triagem nem o Planejador precisam deles; uma etapa com agente próprio fica com eles.
        let agent = crate::domain::extension::Agent { id: "a1".into(), name: "Planejador com Figma".into(), instructions: "Leia o Figma.".into(), model: None };
        AgentRepository::save(&*world.store, &agent).unwrap();
        uc.save_config("p1", PipelineConfig { agents: BTreeMap::from([(Role::Planner, "a1".into())]), ..Default::default() }).unwrap();
        let run = uc.start(StartInput { title: "Corrigir o frete".into(), ..input(None) }).unwrap();
        let bots = Bots::spending(vec![Ok("VEREDITO: CLARO"), Ok("plano")], &world);
        uc.advance(&run.id, &bots).await.unwrap();
        assert_eq!(bots.connectors_off.into_inner().unwrap(), [true, false]);
    }

    #[tokio::test]
    async fn a_session_too_big_is_not_continued() {
        let (world, uc, _) = setup(true);
        let run = uc.start(input(Some("loja-7"))).unwrap();
        let bots = Bots::spending(vec![Ok("VEREDITO: CLARO"), Ok("plano v1")], &world);
        uc.advance(&run.id, &bots).await.unwrap();
        let planner = uc.detail(&run.id).unwrap().stages[1].conversation_id.clone();
        world.store.set_context_percent(&planner, 70).unwrap();
        uc.decide_plan(&run.id, Some("use CSV")).unwrap();
        let bots = Bots::spending(vec![Ok("plano v2")], &world);
        uc.advance(&run.id, &bots).await.unwrap();
        let prompt = bots.prompts.lock().unwrap()[0].clone();
        assert!(prompt.contains("<plano_anterior>\nplano v1") && prompt.contains("use CSV"), "sessão nova, com o plano anterior no prompt");
        let detail = uc.detail(&run.id).unwrap();
        assert_ne!(detail.stages.iter().rfind(|s| s.role == Role::Planner).unwrap().conversation_id, planner);
    }

    #[tokio::test]
    async fn versioned_project_runs_the_whole_sequence_in_a_worktree() {
        let (world, uc, vcs) = setup(true);
        assert!(uc.start(input(None)).is_err(), "sem chave nem pedido");
        assert!(uc.start(input(Some("loja"))).is_err(), "chave inválida");
        let models = TierModels { chatgpt: BTreeMap::from([(crate::domain::pipeline::Tier::Strong, "gpt-forte".into())]), ..Default::default() };
        uc.save_models(models).unwrap();
        let run = uc.start(input(Some("loja-7"))).unwrap();
        assert_eq!((run.mode, run.workdir.as_str(), run.branch.as_deref()), (WorkMode::Worktree, "/dev/loja-esteira-loja-7", Some("lume/esteira-loja-7")));
        assert!(vcs.commits.lock().unwrap().is_empty(), "o clique não espera a cópia: ela é criada na condução");
        let next = uc.start(input(Some("loja-7"))).unwrap();
        assert_eq!(next.workdir, "/dev/loja-esteira-loja-7-2", "a cópia reservada e ainda não criada conta como usada");

        let bots = Bots::spending(vec![Ok("VEREDITO: CLARO"), Ok("## Plano\nfazer X")], &world);
        uc.advance(&run.id, &bots).await.unwrap();
        assert_eq!(vcs.commits.lock().unwrap()[0].1, "worktree /dev/loja-esteira-loja-7 lume/esteira-loja-7 c0", "do commit gravado no início");
        let detail = uc.detail(&run.id).unwrap();
        assert_eq!(detail.run.status, RunStatus::AwaitingApproval);
        assert_eq!(roles(&uc, &run.id), [("triage", "done"), ("planner", "done"), ("approval", "running")]);
        assert_eq!(detail.stages[2].input, "## Plano\nfazer X");
        let triage_conv = world.conversation(&detail.stages[0].conversation_id);
        let planner_conv = world.conversation(&detail.stages[1].conversation_id);
        assert_eq!(planner_conv.provider_models.get("chatgpt").map(String::as_str), Some("gpt-forte"), "o Planejador usa o modelo forte do ChatGPT");
        let planner = &detail.stage_models[&detail.stages[1].id];
        assert_eq!((planner.claude.as_str(), planner.others.get("chatgpt").map(String::as_str)), ("opus", Some("gpt-forte")));
        assert_eq!(detail.stage_usage[&detail.stages[1].id].input, 10, "cada etapa com o que a conversa dela gastou");
        assert_eq!((detail.usage.input, detail.usage.cost_usd.map(|c| (c * 10.0).round())), (20, Some(2.0)), "e o total da execução");
        // Conversar com o Planejador depois não é gasto da execução.
        world.store.add_usage(&detail.stages[1].conversation_id, None, &TokenUsage { input: 500, ..Default::default() }).unwrap();
        assert_eq!(uc.detail(&run.id).unwrap().usage.input, 20);
        assert_eq!((triage_conv.cwd.as_str(), triage_conv.model.as_str(), triage_conv.permission_mode.as_str()), ("/dev/loja-esteira-loja-7", "haiku", "manual"));

        uc.decide_plan(&run.id, Some("use CSV")).unwrap();
        let bots = Bots::new(vec![Ok("plano com CSV")]);
        uc.advance(&run.id, &bots).await.unwrap();
        assert!(bots.prompts.lock().unwrap()[0].contains("use CSV"));
        assert!(uc.decide_plan(&run.id, None).is_ok());

        let bots = Bots::spending(vec![
            Ok("mudei a.rs"),
            Ok("falta tratar erro\nVEREDITO: DEVOLVIDO"),
            Ok("tratei"),
            Ok("VEREDITO: APROVADO"),
            Ok("tudo passou\nVEREDITO: APROVADO"),
            Ok("Dois achados.\n```json\n[{\"id\": \"A1\", \"title\": \"CSV sem cabeçalho\", \"file\": \"a.rs\", \"line\": 3, \"options\": []},\
                {\"id\": \"A2\", \"title\": \"Separador\", \"options\": [\"vírgula\", \"ponto e vírgula\"]}]\n```"),
        ], &world);
        uc.advance(&run.id, &bots).await.unwrap();
        let prompts = bots.prompts.lock().unwrap().clone();
        assert!(prompts[0].contains("plano com CSV") && prompts[2].contains("falta tratar erro"));
        assert!(!prompts[1].contains("desde a sua última revisão"), "a primeira revisão vê a alteração inteira");
        assert!(
            prompts[3].contains("só o que mudou desde a sua última revisão") && prompts[3].contains("mudou de foto1 para foto2") && prompts[3].contains("falta tratar erro"),
            "a revisão seguinte vê só o que mudou depois da anterior e confere o que tinha apontado"
        );
        assert!(prompts[5].contains("chame a ferramenta Skill com `skill: \"code-review\"`") && prompts[5].contains("Não passe `--fix`"), "o Code review roda a skill do CLI, sem alterar nada");
        assert!(
            !prompts[2].contains("<plano_aprovado>") && !prompts[2].contains("Você é o Implementador"),
            "na volta, o Implementador continua a sessão e recebe só o que foi devolvido"
        );
        let detail = uc.detail(&run.id).unwrap();
        let conversations = |role: Role| detail.stages.iter().filter(|s| s.role == role).map(|s| s.conversation_id.clone()).collect::<Vec<_>>();
        let (implementer, reviewer) = (conversations(Role::Implementer), conversations(Role::Reviewer));
        assert!(implementer.len() == 2 && implementer[0] == implementer[1], "as passagens do Implementador dividem a sessão");
        assert!(reviewer.len() == 2 && reviewer[0] == reviewer[1], "as do Revisor também");
        let pass = |role: Role, i: usize| &detail.stage_usage[&detail.stages.iter().filter(|s| s.role == role).nth(i).unwrap().id];
        assert_eq!((pass(Role::Implementer, 0).input, pass(Role::Implementer, 1).input), (10, 10), "cada passagem conta só o que gastou");
        assert_eq!(detail.run.status, RunStatus::AwaitingChoice);
        let choice = detail.stages.last().unwrap();
        assert_eq!((choice.role, choice.status), (Role::ReviewChoice, StageStatus::Running));
        assert!(choice.input.contains("CSV sem cabeçalho"));
        assert!(uc.decide_plan(&run.id, None).is_err(), "não é a parada do plano");
        assert!(uc.decide_review(&run.id, &[ReviewPick { id: "A2".into(), option: None }], None).is_err(), "A2 pede a decisão");

        uc.decide_review(&run.id, &[ReviewPick { id: "A2".into(), option: Some(1) }], Some("mantenha a API")).unwrap();
        let bots = Bots::new(vec![
            Ok("troquei o separador"),
            Ok("VEREDITO: APROVADO"),
            Ok("tudo passou\nVEREDITO: APROVADO"),
            Ok("Relatório\nCOMMIT: Exporta CSV"),
        ]);
        uc.advance(&run.id, &bots).await.unwrap();
        let prompts = bots.prompts.lock().unwrap().clone();
        assert!(prompts[0].contains("Decisão do usuário: ponto e vírgula") && prompts[0].contains("mantenha a API") && !prompts[0].contains("CSV sem cabeçalho"));
        assert!(prompts[1].contains("mudou de foto2 para foto3") && prompts[1].contains("ponto e vírgula"), "depois das correções do code review, o Revisor vê só elas");
        assert!(prompts[3].contains("<code_review>") && prompts[3].contains("Escolha do usuário"), "o Relator sabe o que o code review apontou");
        let detail = uc.detail(&run.id).unwrap();
        assert_eq!((detail.run.status, detail.run.rounds), (RunStatus::Done, 1), "as correções do code review não gastam voltas");
        let fix = detail.stages.iter().filter(|s| s.role == Role::Implementer).last().unwrap();
        assert_eq!(fix.round, 1, "a passagem das correções fica na volta em que estava");
        assert_eq!(detail.commit_message.as_deref(), Some("Exporta CSV"));
        let implementer = world.conversation(&detail.stages.iter().find(|s| s.role == Role::Implementer).unwrap().conversation_id);
        assert_eq!(implementer.permission_mode, "acceptEdits");

        assert!(uc.deliver(&run.id, Delivery::Main, " ", false).is_err(), "sem mensagem");
        assert!(uc.deliver(&run.id, Delivery::Branch, "Exporta CSV", false).is_err(), "nada a entregar");
        *vcs.pending.lock().unwrap() = true;
        let delivered = uc.deliver(&run.id, Delivery::PullRequest, "Exporta CSV", false).unwrap().delivered.unwrap();
        assert_eq!((delivered.branch.as_str(), delivered.pushed, delivered.pr_url.as_deref()), ("lume/esteira-loja-7", true, Some("https://github.com/loja/loja/pull/12")));
        let wt = "/dev/loja-esteira-loja-7".to_owned();
        assert_eq!(
            vcs.commits.lock().unwrap()[1..],
            [(wt.clone(), "Exporta CSV".into()), (wt.clone(), "push origin lume/esteira-loja-7".into()), (wt, "pr main <- lume/esteira-loja-7: Exporta CSV".into())]
        );
        let body = vcs.pr_bodies.lock().unwrap()[0].clone();
        assert_eq!(body, "Relatório", "o relatório sem a linha do commit");
        assert!(uc.deliver(&run.id, Delivery::Main, "x", false).is_err(), "já entregue");
    }

    /// Termina uma execução sem Jira nem etapas opcionais, pronta para entregar.
    async fn finished(uc: &ManagePipelines) -> PipelineRun {
        uc.save_config("p1", PipelineConfig { skipped: vec![Role::Triage, Role::Tester, Role::CodeReview, Role::Reporter], ..Default::default() }).unwrap();
        let run = uc.start(StartInput { request: "Exportar pedidos em CSV".into(), ..input(None) }).unwrap();
        uc.advance(&run.id, &Bots::new(vec![Ok("## Plano")])).await.unwrap();
        uc.decide_plan(&run.id, None).unwrap();
        uc.advance(&run.id, &Bots::new(vec![Ok("fiz"), Ok("VEREDITO: APROVADO")])).await.unwrap();
        let run = uc.get(&run.id).unwrap();
        assert_eq!(run.status, RunStatus::Done);
        run
    }

    #[tokio::test]
    async fn worktree_delivery_to_main_merges_pushes_and_removes_the_copy() {
        let (_world, uc, vcs) = setup(true);
        let run = finished(&uc).await;
        assert_eq!(run.base_branch.as_deref(), Some("main"));
        *vcs.pending.lock().unwrap() = true;
        let delivered = uc.deliver(&run.id, Delivery::Main, "Exporta CSV", true).unwrap().delivered.unwrap();
        assert_eq!((delivered.branch.as_str(), delivered.pushed), ("main", true));
        let log: Vec<String> = vcs.commits.lock().unwrap()[1..].iter().map(|(root, m)| format!("{root}: {m}")).collect();
        let wt = &run.workdir;
        let branch = run.branch.as_deref().unwrap();
        assert_eq!(log, [format!("{wt}: Exporta CSV"), format!("/dev/loja: merge {branch}"), format!("/dev/loja: remove {wt} {branch}"), "/dev/loja: push origin main".into()]);
        assert!(uc.reopen(&run.id, "faltou o cabeçalho", &[]).is_err(), "a cópia isolada foi apagada");
    }

    #[tokio::test]
    async fn conflicting_merge_keeps_the_copy_and_the_run_undelivered() {
        let (_world, uc, vcs) = setup_with(true, FakeVcs { merge_conflict: true, ..Default::default() });
        let run = finished(&uc).await;
        *vcs.pending.lock().unwrap() = true;
        assert!(uc.deliver(&run.id, Delivery::Main, "Exporta CSV", false).is_err());
        assert!(!vcs.commits.lock().unwrap().iter().any(|(_, m)| m.starts_with("remove ")));
        assert!(uc.get(&run.id).unwrap().delivered.is_none(), "dá para tentar de novo");
    }

    #[tokio::test]
    async fn project_without_isolation_works_in_the_folder_and_delivers_on_a_new_branch() {
        let (_world, uc, vcs) = setup_with(false, FakeVcs { pending: Mutex::new(true), ..Default::default() });
        assert!(uc.start(StartInput { request: "Exportar pedidos em CSV".into(), ..input(None) }).is_err(), "a pasta tem alterações suas");
        *vcs.pending.lock().unwrap() = false;
        let run = finished(&uc).await;
        assert_eq!((run.mode, run.workdir.as_str(), run.branch.as_deref()), (WorkMode::InPlace, "/dev/loja", None));
        *vcs.pending.lock().unwrap() = true;
        let delivered = uc.deliver(&run.id, Delivery::Branch, "Exporta CSV", false).unwrap().delivered.unwrap();
        assert!(delivered.branch.starts_with("lume/esteira-") && !delivered.pushed);
        let log: Vec<String> = vcs.commits.lock().unwrap().iter().map(|(_, m)| m.clone()).collect();
        assert_eq!(log, [format!("branch {}", delivered.branch), "Exporta CSV".into()]);
        assert!(uc.deliver(&run.id, Delivery::Main, "x", false).is_err(), "já entregue");
        // Um ajuste é um resultado novo, a entregar de novo.
        uc.reopen(&run.id, "faltou o cabeçalho", &[]).unwrap();
        assert!(uc.get(&run.id).unwrap().delivered.is_none());
    }

    #[tokio::test]
    async fn pull_request_with_merge_lands_on_main_and_cleans_up() {
        let (_world, uc, vcs) = setup(true);
        let run = finished(&uc).await;
        *vcs.pending.lock().unwrap() = true;
        let delivered = uc.deliver(&run.id, Delivery::PullRequestMerge, "Exporta CSV", false).unwrap().delivered.unwrap();
        let url = "https://github.com/loja/loja/pull/12";
        assert_eq!((delivered.kind, delivered.branch.as_str(), delivered.pr_url.as_deref(), delivered.worktree_removed), (Delivery::PullRequestMerge, "main", Some(url), true));
        let log: Vec<String> = vcs.commits.lock().unwrap()[1..].iter().map(|(_, m)| m.clone()).collect();
        let branch = run.branch.as_deref().unwrap();
        assert_eq!(log, ["Exporta CSV".into(), format!("push origin {branch}"), format!("pr main <- {branch}: Exporta CSV"), format!("merge_pr {url}"), "pull origin main".into(), format!("remove {} {branch}", run.workdir)]);
    }

    /// Faz a próxima consulta ao CI ficar na vez (o relógio dos testes não anda).
    fn rewind_ci(uc: &ManagePipelines, run_id: &str) {
        let mut watch = uc.ci(run_id).unwrap();
        watch.checked_at = 0;
        uc.save_ci(run_id, &watch).unwrap();
    }

    fn ci_check(name: &str, bucket: &str) -> crate::domain::ci::Check {
        crate::domain::ci::Check { name: name.into(), bucket: bucket.into(), link: Some("https://github.com/loja/loja/actions/runs/5/job/77".into()) }
    }

    #[tokio::test]
    async fn failing_ci_reopens_the_run_and_the_fix_goes_to_the_same_pull_request() {
        let (_world, uc, vcs) = setup(true);
        let run = finished(&uc).await;
        *vcs.pending.lock().unwrap() = true;
        uc.deliver(&run.id, Delivery::PullRequest, "Exporta CSV", false).unwrap();
        assert_eq!(uc.ci(&run.id).unwrap().status, CiStatus::Watching);

        *vcs.checks.lock().unwrap() = vec![ci_check("testes", "pending")];
        assert!(uc.check_ci().unwrap().is_empty());
        assert!(uc.check_ci().unwrap().is_empty(), "só consulta de minuto em minuto");

        rewind_ci(&uc, &run.id);
        *vcs.checks.lock().unwrap() = vec![ci_check("lint", "pass"), ci_check("testes", "fail")];
        assert_eq!(uc.check_ci().unwrap(), std::slice::from_ref(&run.id));
        let detail = uc.detail(&run.id).unwrap();
        let ci = detail.ci.unwrap();
        assert_eq!((detail.run.status, ci.status, ci.fixes, ci.failed), (RunStatus::Running, CiStatus::Fixing, 1, vec!["testes".to_owned()]));
        let feedback = detail.stages.iter().find(|s| s.role == Role::Feedback).unwrap().output.clone().unwrap();
        assert!(feedback.contains("## testes") && feedback.contains("log do job 77"), "{feedback}");

        // A correção termina: o app faz o commit e o push no ramo, sem abrir outro pull request.
        *vcs.pending.lock().unwrap() = true;
        uc.advance(&run.id, &Bots::new(vec![Ok("corrigi o teste"), Ok("VEREDITO: APROVADO")])).await.unwrap();
        let detail = uc.detail(&run.id).unwrap();
        assert_eq!(detail.run.delivered.unwrap().pr_url.as_deref(), Some("https://github.com/loja/loja/pull/12"));
        assert_eq!(detail.ci.as_ref().map(|c| (c.status, c.fixes)), Some((CiStatus::Watching, 1)));
        let log: Vec<String> = vcs.commits.lock().unwrap().iter().map(|(_, m)| m.clone()).collect();
        assert_eq!(log.iter().filter(|m| m.starts_with("pr ")).count(), 1, "{log:?}");
        assert_eq!(log.last().unwrap(), &format!("push origin {}", run.branch.as_deref().unwrap()));
        assert_eq!(log[log.len() - 2], CI_FIX_MESSAGE);

        rewind_ci(&uc, &run.id);
        *vcs.checks.lock().unwrap() = vec![ci_check("testes", "pass")];
        uc.check_ci().unwrap();
        assert_eq!(uc.ci(&run.id).unwrap().status, CiStatus::Passed);
    }

    #[tokio::test]
    async fn ci_fix_that_changes_nothing_is_not_pushed() {
        let (_world, uc, vcs) = setup(true);
        let run = finished(&uc).await;
        *vcs.pending.lock().unwrap() = true;
        uc.deliver(&run.id, Delivery::PullRequest, "Exporta CSV", false).unwrap();
        *vcs.checks.lock().unwrap() = vec![ci_check("testes", "fail")];
        assert_eq!(uc.check_ci().unwrap().len(), 1);
        // O Implementador não muda nenhum arquivo.
        uc.advance(&run.id, &Bots::new(vec![Ok("não há o que mudar"), Ok("VEREDITO: APROVADO")])).await.unwrap();
        let detail = uc.detail(&run.id).unwrap();
        assert_eq!((detail.ci.unwrap().status, detail.run.delivered.is_none()), (CiStatus::Failed, true));
        let pushes = vcs.commits.lock().unwrap().iter().filter(|(_, m)| m.starts_with("push ")).count();
        assert_eq!(pushes, 1, "só o push da entrega");
    }

    #[tokio::test]
    async fn delivering_again_after_the_pull_request_was_merged_opens_a_new_one() {
        let (_world, uc, vcs) = setup(true);
        let run = finished(&uc).await;
        *vcs.pending.lock().unwrap() = true;
        uc.deliver(&run.id, Delivery::PullRequest, "Exporta CSV", false).unwrap();
        *vcs.pr_closed.lock().unwrap() = true;
        uc.reopen(&run.id, "faltou o cabeçalho", &[]).unwrap();
        uc.advance(&run.id, &Bots::new(vec![Ok("ajustei"), Ok("VEREDITO: APROVADO")])).await.unwrap();
        *vcs.pending.lock().unwrap() = true;
        uc.deliver(&run.id, Delivery::PullRequest, "Cabeçalho", false).unwrap();
        let prs = vcs.commits.lock().unwrap().iter().filter(|(_, m)| m.starts_with("pr ")).count();
        assert_eq!(prs, 2, "o pull request juntado não recebe o ajuste");
        assert_eq!(uc.ci(&run.id).unwrap().fixes, 0);
    }

    #[tokio::test]
    async fn ci_stops_fixing_after_the_limit_and_can_be_stopped() {
        let (_world, uc, vcs) = setup(true);
        let run = finished(&uc).await;
        *vcs.pending.lock().unwrap() = true;
        uc.deliver(&run.id, Delivery::PullRequest, "Exporta CSV", false).unwrap();
        let mut watch = uc.ci(&run.id).unwrap();
        watch.fixes = MAX_CI_FIXES;
        uc.save_ci(&run.id, &watch).unwrap();
        *vcs.checks.lock().unwrap() = vec![ci_check("testes", "fail")];
        assert!(uc.check_ci().unwrap().is_empty());
        assert_eq!((uc.ci(&run.id).unwrap().status, uc.get(&run.id).unwrap().status), (CiStatus::Failed, RunStatus::Done));

        uc.stop_ci(&run.id).unwrap();
        assert_eq!(uc.ci(&run.id).unwrap().status, CiStatus::Stopped);
    }

    #[tokio::test]
    async fn refused_pull_request_merge_leaves_the_pull_request_open() {
        let (_world, uc, vcs) = setup_with(true, FakeVcs { pr_merge_refused: true, ..Default::default() });
        let run = finished(&uc).await;
        *vcs.pending.lock().unwrap() = true;
        let err = uc.deliver(&run.id, Delivery::PullRequestMerge, "Exporta CSV", false).unwrap_err();
        assert!(err.0.contains("pull request foi aberto"), "{}", err.0);
        let delivered = uc.get(&run.id).unwrap().delivered.unwrap();
        assert_eq!((delivered.kind, delivered.worktree_removed), (Delivery::PullRequest, false), "o pull request fica aberto e a cópia também");
    }

    #[tokio::test]
    async fn in_place_retry_reuses_the_branch_and_the_commit_it_made() {
        let (_world, uc, vcs) = setup_with(false, FakeVcs { push_fails: Mutex::new(true), ..Default::default() });
        let run = finished(&uc).await;
        *vcs.pending.lock().unwrap() = true;
        assert!(uc.deliver(&run.id, Delivery::Branch, "Exporta CSV", true).is_err(), "o push falhou");
        *vcs.push_fails.lock().unwrap() = false;
        let delivered = uc.deliver(&run.id, Delivery::Branch, "Exporta CSV", true).unwrap().delivered.unwrap();
        let log: Vec<String> = vcs.commits.lock().unwrap().iter().map(|(_, m)| m.clone()).collect();
        let branch = &delivered.branch;
        assert_eq!(log, [format!("branch {branch}"), "Exporta CSV".into(), format!("push origin {branch}")], "nem ramo novo nem commit repetido");
        // Na main, a pasta precisa estar no ramo de origem (agora ela está no da execução).
        uc.reopen(&run.id, "faltou o cabeçalho", &[]).unwrap();
        uc.advance(&run.id, &Bots::new(vec![Ok("ajustei"), Ok("VEREDITO: APROVADO")])).await.unwrap();
        *vcs.pending.lock().unwrap() = true;
        assert!(uc.deliver(&run.id, Delivery::Main, "Cabeçalho", false).unwrap_err().0.contains("não está no ramo main"));
    }

    #[tokio::test]
    async fn in_place_pull_request_with_merge_returns_the_folder_to_main() {
        let (_world, uc, vcs) = setup_with(false, FakeVcs::default());
        let run = finished(&uc).await;
        *vcs.pending.lock().unwrap() = true;
        let delivered = uc.deliver(&run.id, Delivery::PullRequestMerge, "Exporta CSV", false).unwrap().delivered.unwrap();
        assert_eq!(delivered.branch, "main");
        let log: Vec<String> = vcs.commits.lock().unwrap().iter().map(|(_, m)| m.clone()).collect();
        assert_eq!(log[log.len() - 3..], ["checkout main".to_owned(), "pull origin main".into(), format!("delete {}", uc.get(&run.id).unwrap().branch.unwrap())]);
    }

    #[tokio::test]
    async fn project_config_gives_roles_their_agents_and_skips_optional_stages() {
        use crate::domain::extension::Agent;
        let (world, uc, _vcs) = setup(false);
        let agent = Agent { id: "a1".into(), name: "Revisor rigoroso".into(), instructions: "Seja rigoroso.".into(), model: None };
        AgentRepository::save(&*world.store, &agent).unwrap();
        let bad = PipelineConfig { agents: BTreeMap::from([(Role::Reviewer, "nao-existe".into())]), skipped: vec![], ..Default::default() };
        assert!(uc.save_config("p1", bad).is_err());
        assert!(uc.save_config("p1", PipelineConfig { agents: BTreeMap::new(), skipped: vec![Role::Planner], ..Default::default() }).is_err());
        let config = PipelineConfig {
            agents: BTreeMap::from([(Role::Reviewer, "a1".into())]),
            skipped: vec![Role::Reporter, Role::CodeReview, Role::Triage, Role::Tester],
            efforts: BTreeMap::from([(Role::Planner, "max".into())]),
            ..Default::default()
        };
        uc.save_config("p1", config).unwrap();
        assert_eq!(uc.config("p1").unwrap().skipped, [Role::Triage, Role::Tester, Role::CodeReview, Role::Reporter]);

        let image = |n: &str| Attachment { name: n.into(), kind: crate::domain::chat::AttachmentKind::Image, media_type: "image/png".into(), data: "iVBO".into() };
        let too_many = StartInput { images: (0..=MAX_IMAGES).map(|i| image(&i.to_string())).collect(), ..input(Some("loja-9")) };
        assert!(uc.start(too_many).is_err());
        let run = uc.start(StartInput { title: "Corrigir o cálculo do frete".into(), images: vec![image("a.png"), image("b.png")], ..input(Some("loja-9")) }).unwrap();
        assert_eq!((run.image_count, uc.images(&run.id).unwrap().len()), (2, 2));
        assert_eq!(run.skipped, [Role::Triage, Role::Tester, Role::CodeReview, Role::Reporter, Role::Designer, Role::DesignApproval], "sem design pedido, o Designer não roda");
        // Mudar o projeto depois de começar não muda a execução.
        uc.save_config("p1", PipelineConfig::default()).unwrap();
        assert_eq!(run.jira_url, None, "sem modelo, o site do Jira não é conhecido");
        let picked = uc.start(StartInput { jira_site: Some("https://loja.atlassian.net/".into()), ..input(Some("LOJA-10")) }).unwrap();
        assert_eq!(picked.jira_url.as_deref(), Some("https://loja.atlassian.net/browse/LOJA-10"), "o site vem da lista de onde a task foi escolhida");
        assert!(uc.start(StartInput { jira_site: Some("javascript:x".into()), ..input(Some("LOJA-11")) }).unwrap().jira_url.is_none());
        let bots = Bots::new(vec![Ok("plano")]);
        uc.advance(&run.id, &bots).await.unwrap();
        assert!(bots.prompts.lock().unwrap()[0].contains("Não houve triagem"), "o Planejador lê o Jira sozinho");
        assert_eq!(bots.images.lock().unwrap()[0], 2, "o Planejador recebe as imagens");
        uc.decide_plan(&run.id, None).unwrap();
        let bots = Bots::new(vec![Ok("fiz"), Ok("VEREDITO: APROVADO")]);
        uc.advance(&run.id, &bots).await.unwrap();
        assert_eq!(*bots.images.lock().unwrap(), [2, 0], "o Implementador vê as imagens; o Revisor, só o diff");
        let detail = uc.detail(&run.id).unwrap();
        assert_eq!(detail.run.status, RunStatus::Done);
        assert_eq!(roles(&uc, &run.id), [("planner", "done"), ("approval", "done"), ("implementer", "done"), ("reviewer", "done")]);
        assert_eq!(detail.run.agents.get(&Role::Reviewer).map(|a| a.name.as_str()), Some("Revisor rigoroso"));
        let reviewer_models = &detail.stage_models[&detail.stages.iter().find(|s| s.role == Role::Reviewer).unwrap().id];
        assert_eq!(reviewer_models.claude, "opus", "agente sem modelo próprio usa o do nível");
        let reviewer = detail.stages.iter().find(|s| s.role == Role::Reviewer).unwrap();
        assert_eq!(world.conversation(&reviewer.conversation_id).agent_id.as_deref(), Some("a1"));
        let planner = detail.stages.iter().find(|s| s.role == Role::Planner).unwrap();
        assert_eq!(world.conversation(&planner.conversation_id).effort, "max", "esforço escolhido para o papel");
        assert_eq!(world.conversation(&reviewer.conversation_id).effort, "medium", "sem escolha, o padrão");
        let implementer = detail.stages.iter().find(|s| s.role == Role::Implementer).unwrap();
        assert_eq!(world.conversation(&implementer.conversation_id).agent_id, None);

        // Agente apagado: sai da configuração e salvar de novo não esbarra nele.
        AgentRepository::delete(&*world.store, "a1").unwrap();
        let config = uc.config("p1").unwrap();
        assert!(config.agents.is_empty());
        uc.save_config("p1", PipelineConfig { skipped: vec![Role::Triage], ..config }).unwrap();
    }

    #[test]
    fn default_template_serves_projects_without_their_own() {
        let (_world, uc, _vcs) = setup(false);
        let default = "https://elinfo.atlassian.net/browse/EI-5198";
        assert!(uc.save_default_template(Some("não é task".into())).is_err());
        uc.save_default_template(Some(format!(" {default} "))).unwrap();
        let config = uc.config("p1").unwrap();
        assert_eq!((config.jira_template, config.default_jira_template.as_deref()), (None, Some(default)));
        let run = uc.start(StartInput { request: "Exportar pedidos em CSV".into(), ..input(None) }).unwrap();
        assert_eq!(run.jira_template.as_deref(), Some(default), "sem modelo no projeto, vale o padrão");
        // O do projeto vem antes; salvar o projeto não mexe no padrão.
        uc.save_config("p1", PipelineConfig { jira_template: Some("EI-1".into()), ..Default::default() }).unwrap();
        assert_eq!(uc.config("p1").unwrap().default_jira_template.as_deref(), Some(default));
        let run = uc.start(StartInput { request: "Outro pedido".into(), ..input(None) }).unwrap();
        assert_eq!(run.jira_template.as_deref(), Some("EI-1"));
    }

    #[tokio::test]
    async fn reporter_creates_the_task_from_the_project_template() {
        let (world, uc, _vcs) = setup(false);
        // O Atlassian também no ChatGPT e no Gemini: só o Relator sai com ele liberado para escrever.
        let bridges = r#"[{"name":"claude.ai Atlassian","display_name":"Atlassian","endpoint":"https://mcp.atlassian.com/v1/mcp"},{"name":"claude.ai Gmail","display_name":"Gmail","endpoint":"https://gmail.mcp.claude.com/mcp"}]"#;
        world.store.set_text(super::super::extensions::BRIDGES_KEY, bridges).unwrap();
        let template = "https://elinfo.atlassian.net/browse/EI-5198";
        assert!(uc.save_config("p1", PipelineConfig { jira_template: Some("não é task".into()), ..Default::default() }).is_err());
        uc.save_config("p1", PipelineConfig { jira_template: Some(format!(" {template} ")), skipped: vec![Role::Triage, Role::Tester], ..Default::default() }).unwrap();
        assert_eq!(uc.config("p1").unwrap().jira_template.as_deref(), Some(template));
        let run = uc.start(StartInput { request: "Exportar pedidos em CSV".into(), ..input(None) }).unwrap();
        assert_eq!(run.jira_template.as_deref(), Some(template));
        uc.advance(&run.id, &Bots::new(vec![Ok("plano")])).await.unwrap();
        uc.decide_plan(&run.id, None).unwrap();
        let bots = Bots::new(vec![Ok("fiz"), Ok("VEREDITO: APROVADO"), Ok("Nada a corrigir.\n```json\n[]\n```"), Ok("Relatório\nTASK_CRIADA: EI-6001\nCOMMIT: Exporta CSV")]);
        uc.advance(&run.id, &bots).await.unwrap();
        assert!(bots.prompts.lock().unwrap()[3].contains("seguindo o modelo https://elinfo.atlassian.net/browse/EI-5198"));
        let done = uc.detail(&run.id).unwrap().run;
        assert_eq!(done.status, RunStatus::Done);
        assert_eq!((done.jira_key.as_deref(), done.jira_url.as_deref()), (Some("EI-6001"), Some("https://elinfo.atlassian.net/browse/EI-6001")));
        let stages = uc.detail(&run.id).unwrap().stages;
        let allowed = |role: Role| world.conversation(&stages.iter().find(|s| s.role == role).unwrap().conversation_id).allowed_tools;
        assert_eq!(allowed(Role::Reporter), ["mcp__lume-atlassian"]);
        assert!(allowed(Role::Planner).is_empty() && allowed(Role::Implementer).is_empty());
    }

    #[tokio::test]
    async fn finished_run_reopens_with_the_user_adjustment_without_a_new_jira_task() {
        let (_world, uc, _vcs) = setup(false);
        uc.save_config("p1", PipelineConfig {
            jira_template: Some("https://elinfo.atlassian.net/browse/EI-5198".into()),
            skipped: vec![Role::Triage],
            ..Default::default()
        })
        .unwrap();
        let run = uc.start(StartInput { request: "Exportar pedidos em CSV".into(), ..input(None) }).unwrap();
        assert!(uc.reopen(&run.id, "x", &[]).is_err(), "só concluída");
        uc.advance(&run.id, &Bots::new(vec![Ok("plano")])).await.unwrap();
        uc.decide_plan(&run.id, None).unwrap();
        let first = Bots::new(vec![
            Ok("fiz"),
            Ok("falta X\nVEREDITO: DEVOLVIDO"),
            Ok("corrigi"),
            Ok("VEREDITO: APROVADO"),
            Ok("VEREDITO: APROVADO"),
            Ok("```json\n[]\n```"),
            Ok("TASK_CRIADA: https://elinfo.atlassian.net/browse/EI-6001\nCOMMIT: x"),
        ]);
        uc.advance(&run.id, &first).await.unwrap();
        assert_eq!(uc.detail(&run.id).unwrap().run.rounds, 1);

        assert!(uc.reopen(&run.id, "  ", &[]).is_err());
        let print = Attachment { name: "print.png".into(), kind: crate::domain::chat::AttachmentKind::Image, media_type: "image/png".into(), data: "iVBO".into() };
        uc.reopen(&run.id, "O botão exporta o arquivo vazio", std::slice::from_ref(&print)).unwrap();
        let again = Bots::new(vec![Ok("ajustei"), Ok("VEREDITO: APROVADO"), Ok("VEREDITO: APROVADO"), Ok("```json\n[]\n```"), Ok("Escrevi a Solução na EI-6001\nCOMMIT: y")]);
        uc.advance(&run.id, &again).await.unwrap();
        let prompts = again.prompts.lock().unwrap().clone();
        assert!(prompts[0].contains("<ajuste_do_usuario>\nO botão exporta o arquivo vazio") && !prompts[0].contains("falta X"), "o Implementador recebe o ajuste, não a devolução antiga");
        assert!(prompts[0].contains("anexou ao ajuste 1 imagem"), "o Implementador sabe dos prints do ajuste");
        assert_eq!(again.images.lock().unwrap()[..2], [1, 0], "o print do ajuste vai só ao Implementador");
        assert!(prompts[1].contains("Ajuste pedido pelo usuário depois de testar: O botão exporta o arquivo vazio"));
        assert!(prompts[3].contains("os caminhos dos arquivos que o Implementador alterou"), "cada reabertura é um ciclo novo, com o seu code review");
        assert!(prompts[4].contains("Escreva na task EI-6001") && prompts[4].contains("não comente") && !prompts[4].contains("crie uma no Jira"), "escreve a Solução na mesma task, sem criar outra");
        let detail = uc.detail(&run.id).unwrap();
        assert_eq!((detail.run.status, detail.run.rounds, detail.run.jira_key.as_deref()), (RunStatus::Done, 0, Some("EI-6001")));
        let implementer_rounds: Vec<i64> = detail.stages.iter().filter(|s| s.role == Role::Implementer).map(|s| s.round).collect();
        assert_eq!(implementer_rounds, [0, 1, 0], "a reabertura recomeça a contagem de voltas");
    }

    #[tokio::test]
    async fn run_stopped_at_the_round_limit_resumes_with_the_rounds_reset() {
        let (_world, uc, _vcs) = setup(false);
        uc.save_config("p1", PipelineConfig { skipped: vec![Role::Triage, Role::Tester, Role::CodeReview, Role::Reporter], ..Default::default() }).unwrap();
        let run = uc.start(StartInput { request: "Exportar pedidos em CSV".into(), ..input(None) }).unwrap();
        uc.advance(&run.id, &Bots::new(vec![Ok("plano")])).await.unwrap();
        uc.decide_plan(&run.id, None).unwrap();
        let mut replies = Vec::new();
        for i in 0..=MAX_ROUNDS {
            replies.push(Ok("fiz"));
            replies.push(Ok(if i == MAX_ROUNDS { "falta Y\nVEREDITO: DEVOLVIDO" } else { "falta X\nVEREDITO: DEVOLVIDO" }));
        }
        uc.advance(&run.id, &Bots::new(replies)).await.unwrap();
        let stopped = uc.detail(&run.id).unwrap();
        assert_eq!((stopped.run.status, stopped.run.rounds, stopped.round_limit), (RunStatus::Failed, MAX_ROUNDS, true));

        uc.retry(&run.id).unwrap();
        let bots = Bots::new(vec![Ok("corrigi Y"), Ok("VEREDITO: APROVADO")]);
        uc.advance(&run.id, &bots).await.unwrap();
        assert!(bots.prompts.lock().unwrap()[0].contains("falta Y"), "o Implementador recebe a última devolução");
        let detail = uc.detail(&run.id).unwrap();
        assert_eq!((detail.run.status, detail.run.rounds), (RunStatus::Done, 1), "a correção depois da retomada é a volta 1");
        assert!(detail.stages.iter().any(|s| s.role == Role::Resume) && !detail.round_limit);
    }

    #[tokio::test]
    async fn unversioned_project_works_in_the_folder_and_stops_on_vague_tasks() {
        let (_world, uc, vcs) = setup(false);
        let run = uc.start(StartInput { title: "Corrigir o cálculo do frete".into(), ..input(None) }).unwrap();
        assert_eq!((run.mode, run.workdir.as_str(), run.branch), (WorkMode::Direct, "/dev/loja", None));
        assert!(vcs.commits.lock().unwrap().is_empty(), "sem worktree");
        let bots = Bots::new(vec![Ok("não sei qual frete\nVEREDITO: VAGO")]);
        uc.advance(&run.id, &bots).await.unwrap();
        assert_eq!(uc.detail(&run.id).unwrap().run.status, RunStatus::NeedsInfo);
        assert!(uc.retry(&run.id).is_err());
        assert!(uc.deliver(&run.id, Delivery::Main, "x", false).is_err(), "sem git, nada a entregar");
        uc.delete(&run.id).unwrap();
        assert!(uc.list().unwrap().is_empty());

        let only_request = uc.start(StartInput { request: "Corrigir o frete\ncom CEP vazio".into(), ..input(None) }).unwrap();
        assert_eq!(only_request.title, "Corrigir o frete", "sem título, vale a primeira linha do pedido");
    }

    /// Para a primeira etapa no limite (com ou sem trabalho feito), retoma e devolve a etapa parada e a que rodou depois.
    async fn stop_at_limit_and_resume(continuing: bool) -> (StageRun, StageRun, Vec<String>) {
        let (world, uc, _vcs) = setup(false);
        let run = uc.start(StartInput { request: "Trocar a cor do botão".into(), title: "Cor".into(), ..input(None) }).unwrap();
        let bots = Bots { parks_once: Mutex::new(Some((uc.parked.clone(), continuing))), ..Bots::spending(vec![Ok("feito")], &world) };
        uc.advance(&run.id, &bots).await.unwrap();
        let stopped = uc.detail(&run.id).unwrap();
        let parked = stopped.stages.last().unwrap().clone();
        assert_eq!((stopped.run.status, parked.status, stopped.waiting_account), (RunStatus::Failed, StageStatus::Failed, true));
        uc.retry(&run.id).unwrap();
        uc.advance(&run.id, &bots).await.unwrap();
        let again = uc.detail(&run.id).unwrap().stages[stopped.stages.len()].clone();
        assert_eq!(again.role, parked.role);
        let prompts = bots.prompts.lock().unwrap().clone();
        (parked, again, prompts)
    }

    #[tokio::test]
    async fn stage_stopped_mid_work_continues_its_session_when_resumed() {
        let (parked, again, prompts) = stop_at_limit_and_resume(true).await;
        assert_eq!(again.conversation_id, parked.conversation_id, "a mesma sessão, com o que já foi feito");
        assert_eq!((prompts[0].as_str(), again.input.as_str()), (CONTINUE_STAGE_PROMPT, CONTINUE_STAGE_PROMPT), "só o pedido de continuar");
    }

    #[tokio::test]
    async fn continuation_stopped_again_before_new_work_still_continues_the_session() {
        let (world, uc, _vcs) = setup(false);
        let run = uc.start(StartInput { request: "Trocar a cor do botão".into(), title: "Cor".into(), ..input(None) }).unwrap();
        let first = Bots { parks_once: Mutex::new(Some((uc.parked.clone(), true))), ..Bots::spending(vec![], &world) };
        uc.advance(&run.id, &first).await.unwrap();
        let parked = uc.detail(&run.id).unwrap().stages.last().unwrap().clone();
        // A continuação para no limite logo de cara: nenhuma conta trabalhou nela.
        uc.retry(&run.id).unwrap();
        let second = Bots { parks_once: Mutex::new(Some((uc.parked.clone(), false))), ..Bots::spending(vec![], &world) };
        uc.advance(&run.id, &second).await.unwrap();
        uc.retry(&run.id).unwrap();
        let third = Bots::spending(vec![Ok("feito")], &world);
        uc.advance(&run.id, &third).await.unwrap();
        let again = uc.detail(&run.id).unwrap().stages[2].clone();
        assert_eq!(again.conversation_id, parked.conversation_id, "a sessão com o trabalho da primeira tentativa");
        assert_eq!(third.prompts.lock().unwrap()[0], CONTINUE_STAGE_PROMPT);
    }

    #[tokio::test]
    async fn continuation_that_fails_midway_still_continues_the_session_on_retry() {
        let (world, uc, _vcs) = setup(false);
        let run = uc.start(StartInput { request: "Trocar a cor do botão".into(), title: "Cor".into(), ..input(None) }).unwrap();
        let first = Bots { parks_once: Mutex::new(Some((uc.parked.clone(), true))), ..Bots::spending(vec![], &world) };
        uc.advance(&run.id, &first).await.unwrap();
        let parked = uc.detail(&run.id).unwrap().stages.last().unwrap().clone();
        // A continuação cai por outro motivo (ou o app fecha no meio dela).
        uc.retry(&run.id).unwrap();
        uc.advance(&run.id, &Bots::spending(vec![Err(AppError("caiu".into()))], &world)).await.unwrap();
        uc.retry(&run.id).unwrap();
        let third = Bots::spending(vec![Ok("feito")], &world);
        uc.advance(&run.id, &third).await.unwrap();
        assert_eq!(uc.detail(&run.id).unwrap().stages[2].conversation_id, parked.conversation_id);
        assert_eq!(third.prompts.lock().unwrap()[0], CONTINUE_STAGE_PROMPT);
    }

    #[tokio::test]
    async fn stage_stopped_before_any_work_starts_over_when_resumed() {
        let (parked, again, prompts) = stop_at_limit_and_resume(false).await;
        assert_ne!(again.conversation_id, parked.conversation_id);
        assert_eq!(prompts[0], parked.input, "o pedido inteiro da etapa, de novo");
    }

    #[tokio::test]
    async fn run_stopped_with_every_account_limited_waits_and_resumes() {
        let (_world, uc, _vcs) = setup(false);
        let run = uc.start(StartInput { request: "Trocar a cor do botão".into(), title: "Cor".into(), ..input(None) }).unwrap();
        let bots = Bots { parks_on: Some(uc.parked.clone()), ..Bots::new(vec![]) };
        uc.advance(&run.id, &bots).await.unwrap();
        let detail = uc.detail(&run.id).unwrap();
        assert_eq!((detail.run.status, detail.waiting_account, detail.resume_at), (RunStatus::Failed, true, Some(5000)));
        assert!(detail.run.note.unwrap().contains("continua sozinha"));
        assert!(uc.parked.all().is_empty(), "a espera passa da conversa da etapa para a execução");
        assert_eq!(uc.waiting_for_account().unwrap(), std::slice::from_ref(&run.id));

        uc.stop_waiting(&run.id).unwrap();
        assert!(uc.waiting_for_account().unwrap().is_empty() && !uc.detail(&run.id).unwrap().waiting_account);

        uc.retry(&run.id).unwrap();
        uc.advance(&run.id, &bots).await.unwrap();
        assert_eq!(uc.waiting_for_account().unwrap(), std::slice::from_ref(&run.id));
        uc.retry(&run.id).unwrap();
        assert!(uc.waiting_for_account().unwrap().is_empty(), "retomar tira da espera");
    }

    #[tokio::test]
    async fn failed_stage_is_retried_and_crash_is_recovered() {
        let (_world, uc, _vcs) = setup(false);
        let run = uc.start(StartInput { request: "Trocar a cor do botão".into(), title: "Cor".into(), ..input(None) }).unwrap();
        assert_eq!(run.jira_key, None);
        let bots = Bots::new(vec![Err(AppError("todas as contas no limite".into()))]);
        uc.advance(&run.id, &bots).await.unwrap();
        let detail = uc.detail(&run.id).unwrap();
        assert_eq!(detail.run.status, RunStatus::Failed);
        assert!(detail.run.note.unwrap().contains("todas as contas no limite"));

        uc.retry(&run.id).unwrap();
        let bots = Bots::new(vec![Ok("citou\nTASK: LOJA-12\nVEREDITO: CLARO"), Ok("plano")]);
        uc.advance(&run.id, &bots).await.unwrap();
        assert_eq!(uc.detail(&run.id).unwrap().run.jira_key, None, "só vale a task que o usuário escolheu");
        assert!(!bots.prompts.lock().unwrap()[1].contains("Task do Jira"));
        assert_eq!(roles(&uc, &run.id), [("triage", "failed"), ("triage", "done"), ("planner", "done"), ("approval", "running")]);

        // Cancelar na parada de aprovação encerra na hora.
        uc.cancel(&run.id, &bots).unwrap();
        assert_eq!(uc.detail(&run.id).unwrap().run.status, RunStatus::Cancelled);

        // Uma execução que estava rodando quando o app fechou vira falha retomável.
        let other = uc.start(StartInput { title: "Outra tarefa qualquer".into(), ..input(None) }).unwrap();
        let stage = StageRun {
            id: "s".into(),
            run_id: other.id.clone(),
            role: Role::Triage,
            round: 0,
            status: StageStatus::Running,
            conversation_id: "c".into(),
            input: String::new(),
            output: None,
            started_at: 1000,
            finished_at: None,
        };
        uc.pipelines.save_stage(&stage).unwrap();
        uc.recover().unwrap();
        assert_eq!(uc.detail(&other.id).unwrap().run.status, RunStatus::Failed);
        assert!(uc.retry(&other.id).is_ok());
    }
}
