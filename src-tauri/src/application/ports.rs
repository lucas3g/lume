//! Portas: o que os casos de uso exigem do mundo externo.
//! A infraestrutura implementa; a aplicação só conhece estes contratos.

use super::{AppResult, ChatEvent, TurnControl};
use crate::domain::{
    account::{Account, Identity, ModelOption, Provider, UsageLimit},
    chat::{Attachment, Conversation, Message, RateInfo, Switch, TokenUsage, TurnEnd, TurnEvent, TurnRequest},
    extension::{AccountConnector, Agent, Connector, Skill, SkillRules},
    mcp::McpServer,
    history::{HistSession, HistoryStatus, ImportedSession, Snippet},
    pipeline::{PipelineRun, StageRun},
    project::{MemoryFile, Project, ProjectFile},
    schedule::Task,
    store::{PluginListing, ServerListing},
    workspace::{FileEntry, FileView, WorkspaceStatus},
};
use async_trait::async_trait;

pub trait AccountRepository: Send + Sync {
    fn all(&self) -> AppResult<Vec<Account>>;
    fn insert(&self, id: &str, name: &str, provider: Provider, identity: &Identity, config_dir: Option<&str>) -> AppResult<()>;
    fn delete(&self, id: &str) -> AppResult<()>;
    fn set_enabled(&self, id: &str, enabled: bool) -> AppResult<()>;
    fn set_name(&self, id: &str, name: &str) -> AppResult<()>;
    fn set_identity(&self, id: &str, identity: &Identity) -> AppResult<()>;
    fn set_auth(&self, id: &str, ok: bool) -> AppResult<()>;
    /// Liga a conta a um perfil próprio (`None` = login do computador).
    fn set_config_dir(&self, id: &str, config_dir: Option<&str>) -> AppResult<()>;
    fn set_limited(&self, id: &str, until: Option<i64>) -> AppResult<()>;
    fn set_usage(&self, id: &str, rate: &RateInfo) -> AppResult<()>;
    fn reorder(&self, ids: &[String]) -> AppResult<()>;
}

pub trait ConversationRepository: Send + Sync {
    fn list(&self) -> AppResult<Vec<Conversation>>;
    fn get(&self, id: &str) -> AppResult<Option<Conversation>>;
    fn insert(&self, id: &str, title: &str, model: &str, cwd: &str, kind: &str, session: Option<&str>) -> AppResult<()>;
    /// Libera de vez uma ferramenta nesta conversa.
    fn allow_tool(&self, id: &str, tool: &str) -> AppResult<()>;
    fn update(&self, id: &str, title: Option<&str>, session: Option<&str>, model: Option<&str>) -> AppResult<()>;
    /// Registra em qual serviço a sessão da conversa existe.
    fn set_session_provider(&self, id: &str, provider: Provider) -> AppResult<()>;
    /// Cria `new_id` com as configurações de `source_id` (sem a sessão do provedor)
    /// e as mensagens de id menor que `before_message`.
    fn copy(&self, source_id: &str, new_id: &str, title: &str, before_message: i64) -> AppResult<()>;
    fn set_agent(&self, id: &str, agent_id: Option<&str>) -> AppResult<()>;
    fn set_project(&self, id: &str, project_id: Option<&str>) -> AppResult<()>;
    fn set_context_percent(&self, id: &str, percent: i64) -> AppResult<()>;
    /// Esquece a sessão do provedor (e o contexto que ela ocupava): a próxima começa outra.
    fn forget_session(&self, id: &str) -> AppResult<()>;
    /// Soma os tokens de um turno aos que a conversa já gastou.
    /// Soma o gasto ao total da conversa e o registra com a hora e a conta, para o painel de uso.
    fn add_usage(&self, id: &str, account_id: Option<&str>, usage: &TokenUsage) -> AppResult<()>;
    /// Tokens que a conversa gastou até agora (vazio se ainda nenhum turno informou).
    fn usage(&self, id: &str) -> AppResult<TokenUsage>;
    fn set_effort(&self, id: &str, effort: &str) -> AppResult<()>;
    /// Modelo da conversa em cada serviço que não é o Claude.
    fn set_provider_models(&self, id: &str, models: &std::collections::BTreeMap<String, String>) -> AppResult<()>;
    fn set_permission_mode(&self, id: &str, mode: &str) -> AppResult<()>;
    fn delete(&self, id: &str) -> AppResult<()>;
    fn messages(&self, conversation_id: &str) -> AppResult<Vec<Message>>;
    fn add_message(
        &self,
        conversation_id: &str,
        role: &str,
        content: &str,
        account_id: Option<&str>,
        meta: Option<&str>,
    ) -> AppResult<()>;
    fn message_count(&self, conversation_id: &str) -> AppResult<i64>;
    /// A mensagem mais nova do usuário ou do assistente que contém o termo, uma por conversa, das
    /// mais novas para as mais antigas: (conversa, título dela, texto, quando).
    fn search_messages(&self, query: &str, limit: usize) -> AppResult<Vec<(String, String, String, i64)>>;
    /// Metadados guardados com a mensagem (`None` se ela não existe ou não tem).
    fn message_meta(&self, message_id: i64) -> AppResult<Option<String>>;
    /// Grava um passo (JSON) do subagente criado pela chamada `parent`.
    fn add_subagent_step(&self, conversation_id: &str, parent: &str, step: &str) -> AppResult<()>;
    /// Passos de todos os subagentes da conversa, em ordem: (chamada, passo em JSON).
    fn subagent_steps(&self, conversation_id: &str) -> AppResult<Vec<(String, String)>>;
}

pub trait ProjectRepository: Send + Sync {
    fn list(&self) -> AppResult<Vec<Project>>;
    fn get(&self, id: &str) -> AppResult<Option<Project>>;
    fn save(&self, project: &Project) -> AppResult<()>;
    /// Remove o projeto e seus arquivos; as conversas ficam sem projeto.
    fn delete(&self, id: &str) -> AppResult<()>;
    fn files(&self, project_id: &str) -> AppResult<Vec<ProjectFile>>;
    /// Arquivos de conhecimento com o conteúdo: (nome, texto).
    fn knowledge(&self, project_id: &str) -> AppResult<Vec<(String, String)>>;
    fn add_file(&self, id: &str, project_id: &str, name: &str, content: &str) -> AppResult<()>;
    fn remove_file(&self, file_id: &str) -> AppResult<()>;
}

pub trait TaskRepository: Send + Sync {
    fn list(&self) -> AppResult<Vec<Task>>;
    fn get(&self, id: &str) -> AppResult<Option<Task>>;
    /// Cria ou substitui a tarefa.
    fn save(&self, task: &Task) -> AppResult<()>;
    fn delete(&self, id: &str) -> AppResult<()>;
}

/// Execuções da esteira de bots e o registro das etapas.
pub trait PipelineRepository: Send + Sync {
    /// Execuções, das mais recentes para as mais antigas.
    fn runs(&self) -> AppResult<Vec<PipelineRun>>;
    fn run(&self, id: &str) -> AppResult<Option<PipelineRun>>;
    /// Cria ou substitui a execução.
    fn save_run(&self, run: &PipelineRun) -> AppResult<()>;
    /// Etapas da execução, na ordem em que começaram.
    fn stages(&self, run_id: &str) -> AppResult<Vec<StageRun>>;
    /// Cria ou substitui a etapa.
    fn save_stage(&self, stage: &StageRun) -> AppResult<()>;
    /// Apaga a execução, o registro das etapas e as imagens.
    fn delete_run(&self, id: &str) -> AppResult<()>;
    /// Guarda as imagens coladas no pedido, na ordem.
    fn save_images(&self, run_id: &str, images: &[Attachment]) -> AppResult<()>;
    fn images(&self, run_id: &str) -> AppResult<Vec<Attachment>>;
    /// Guarda o que a etapa gastou ao terminar: a conversa dela pode continuar depois, fora da execução.
    fn set_stage_usage(&self, stage_id: &str, usage: &TokenUsage) -> AppResult<()>;
    /// Gasto guardado de cada etapa (por id) da execução.
    fn stage_usage(&self, run_id: &str) -> AppResult<std::collections::BTreeMap<String, TokenUsage>>;
}

/// Roda uma etapa da esteira: um turno na conversa dela, com troca de conta quando o
/// limite acaba. Devolve a resposta final do bot.
#[async_trait]
pub trait StageRunner: Send + Sync {
    /// `images` vão anexadas ao pedido da etapa.
    async fn run(&self, conversation_id: &str, prompt: &str, images: Vec<Attachment>) -> AppResult<String>;
    /// Interrompe o turno em andamento na conversa.
    fn cancel(&self, conversation_id: &str);
}

/// Cópia em disco dos arquivos de conhecimento de cada projeto, para o assistente ler
/// sob demanda em vez de receber o conteúdo no prompt.
pub trait KnowledgeFolder: Send + Sync {
    /// Deixa a pasta do projeto com exatamente estes arquivos (nome, conteúdo) e devolve o caminho dela.
    fn sync(&self, project_id: &str, files: &[(String, String)]) -> AppResult<String>;
    /// Apaga a pasta do projeto.
    fn remove(&self, project_id: &str) -> AppResult<()>;
}

/// Memória que o Claude Code mantém por pasta de projeto (arquivos Markdown).
pub trait MemoryStore: Send + Sync {
    fn list(&self, folder: &str) -> AppResult<Vec<MemoryFile>>;
    fn read(&self, folder: &str, name: &str) -> AppResult<String>;
    fn write(&self, folder: &str, name: &str, content: &str) -> AppResult<()>;
    fn remove(&self, folder: &str, name: &str) -> AppResult<()>;
}

/// Arquivos da pasta de uma sessão. Os caminhos são relativos a `root`.
pub trait Workspace: Send + Sync {
    fn entries(&self, root: &str, dir: &str) -> AppResult<Vec<FileEntry>>;
    fn read(&self, root: &str, path: &str) -> AppResult<FileView>;
}

pub trait VersionControl: Send + Sync {
    /// Situação da pasta; `is_repo` falso quando ela não é um repositório.
    fn status(&self, root: &str) -> WorkspaceStatus;
    fn diff(&self, root: &str, path: &str) -> AppResult<String>;
    /// Registra todas as alterações em um commit.
    fn commit(&self, root: &str, message: &str) -> AppResult<()>;
    /// Cria uma cópia de trabalho isolada do repositório em `path`, no ramo novo `branch`, a partir
    /// de `from` (sem ele, do HEAD). Se falhar, a pasta e o ramo que a tentativa criou saem.
    fn add_worktree(&self, root: &str, path: &str, branch: &str, from: Option<&str>) -> AppResult<()>;
    /// Descarta uma cópia que ficou pela metade (ex.: o app fechou durante o checkout), sem
    /// pedir que esteja limpa, e apaga o ramo dela.
    fn discard_worktree(&self, root: &str, path: &str, branch: &str);
    /// Caminhos das cópias de trabalho que o repositório já tem (inclusive a principal).
    fn worktrees(&self, root: &str) -> AppResult<Vec<String>>;
    /// Diz se o repositório já tem o ramo local `branch` (ele fica depois que a cópia é removida).
    fn has_branch(&self, root: &str, branch: &str) -> bool;
    /// Foto da pasta como está agora (versionados e novos, fora os ignorados), sem mexer no que o
    /// usuário preparou para commit nem nos arquivos. `None` se não for repositório.
    fn snapshot(&self, root: &str) -> Option<String>;
    /// O que mudou entre duas fotos.
    fn diff_between(&self, root: &str, from: &str, to: &str) -> AppResult<String>;
    /// A pasta está dentro de um repositório git.
    fn is_repo(&self, root: &str) -> bool;
    /// Ramo em que a pasta está (nenhum se o HEAD está solto).
    fn current_branch(&self, root: &str) -> Option<String>;
    /// Remoto para onde enviar (o `origin`, se houver; senão o primeiro).
    fn remote(&self, root: &str) -> Option<String>;
    /// Cria o ramo `branch` a partir do atual e passa a pasta para ele.
    fn create_branch(&self, root: &str, branch: &str) -> AppResult<()>;
    /// Traz `branch` para o ramo atual da pasta: avanço direto quando dá, senão um merge;
    /// com conflito, desfaz o merge e devolve o erro.
    fn merge(&self, root: &str, branch: &str) -> AppResult<()>;
    /// Envia o ramo ao remoto e passa a acompanhá-lo.
    fn push(&self, root: &str, remote: &str, branch: &str) -> AppResult<()>;
    /// Apaga a cópia isolada em `path` e o ramo dela.
    fn remove_worktree(&self, root: &str, path: &str, branch: &str) -> AppResult<()>;
    /// Commit atual da pasta.
    fn head(&self, root: &str) -> Option<String>;
    /// Commits feitos na pasta desde `commit`.
    fn commits_since(&self, root: &str, commit: &str) -> u32;
    /// Passa a pasta para o ramo `branch`.
    fn checkout(&self, root: &str, branch: &str) -> AppResult<()>;
    /// Traz o que o remoto tem no ramo (só avanço direto).
    fn pull(&self, root: &str, remote: &str, branch: &str) -> AppResult<()>;
    /// Apaga o ramo local, se ele já foi juntado.
    fn delete_branch(&self, root: &str, branch: &str) -> AppResult<()>;
    /// Junta o pull request pelo `gh` e apaga o ramo dele no remoto.
    fn merge_pr(&self, root: &str, url: &str, remote: &str, branch: &str) -> AppResult<()>;
    /// O `gh` está instalado e com login, para abrir pull requests.
    fn gh_ready(&self) -> bool;
    /// Abre o pull request de `head` para `base` com o `gh` e devolve o link dele.
    fn open_pr(&self, root: &str, base: &str, head: &str, title: &str, body: &str) -> AppResult<String>;
    /// Checks do pull request; vazio enquanto o GitHub não informa nenhum.
    fn pr_checks(&self, root: &str, url: &str) -> AppResult<Vec<crate::domain::ci::Check>>;
    /// O pull request ainda está aberto (nem juntado nem fechado).
    fn pr_open(&self, root: &str, url: &str) -> bool;
    /// Log das etapas que falharam num job do GitHub Actions.
    fn failed_log(&self, root: &str, job_id: &str) -> Option<String>;
    /// Jobs e passos de uma execução do GitHub Actions; sem `repo`, a do repositório da pasta.
    fn ci_run(&self, root: &str, run_id: &str, repo: Option<&str>) -> AppResult<crate::domain::ci::CiRun>;
}

/// Lê um arquivo escolhido pelo usuário para uso como anexo.
pub trait FileLoader: Send + Sync {
    fn load(&self, path: &str) -> AppResult<Attachment>;
}

/// Grava um texto no local escolhido pelo usuário (ex.: exportar um artifact).
pub trait FileSaver: Send + Sync {
    fn save(&self, path: &str, content: &str) -> AppResult<()>;
}

pub trait SkillRepository: Send + Sync {
    /// Skills conhecidas: as pessoais deste computador e as vistas em uso.
    fn catalog(&self) -> AppResult<Vec<Skill>>;
    /// Registra os nomes de skills informados pelo provedor.
    fn remember(&self, names: &[String]) -> AppResult<()>;
    fn rules(&self, scope: &str) -> AppResult<SkillRules>;
    fn set_rule(&self, scope: &str, skill: &str, enabled: bool) -> AppResult<()>;
}

pub trait AgentRepository: Send + Sync {
    fn list(&self) -> AppResult<Vec<Agent>>;
    fn get(&self, id: &str) -> AppResult<Option<Agent>>;
    fn save(&self, agent: &Agent) -> AppResult<()>;
    fn delete(&self, id: &str) -> AppResult<()>;
}

pub trait ConnectorRepository: Send + Sync {
    fn list(&self) -> AppResult<Vec<Connector>>;
    fn insert(&self, id: &str, name: &str, config: &str) -> AppResult<()>;
    fn set_enabled(&self, id: &str, enabled: bool) -> AppResult<()>;
    /// Situação informada pelo provedor, pela chave MCP do conector.
    fn set_status(&self, key: &str, status: &str) -> AppResult<()>;
    fn delete(&self, id: &str) -> AppResult<()>;
}

/// Catálogo de plugins (skills) dos marketplaces configurados no Claude Code.
pub trait PluginCatalog: Send + Sync {
    fn listings(&self) -> AppResult<Vec<PluginListing>>;
    fn install(&self, id: &str) -> AppResult<()>;
    fn uninstall(&self, id: &str) -> AppResult<()>;
    /// Atualiza os marketplaces a partir das fontes.
    fn refresh(&self) -> AppResult<()>;
}

/// Diretório público de servidores MCP, paginado por cursor.
pub trait ServerDirectory: Send + Sync {
    fn search(&self, query: &str, cursor: Option<&str>) -> AppResult<(Vec<ServerListing>, Option<String>)>;
}

/// Ícone (favicon) do serviço de um domínio; `None` quando não há.
pub trait IconSource: Send + Sync {
    fn icon(&self, domain: &str) -> AppResult<Option<Vec<u8>>>;
}

/// Baixa um arquivo da internet; recusa o que passar de `max_bytes`.
pub trait Downloader: Send + Sync {
    fn download(&self, url: &str, max_bytes: usize) -> AppResult<Vec<u8>>;
}

/// Conectores que o Claude Code carrega para uma conta (`config_dir` é o perfil dela).
pub trait AccountConnectors: Send + Sync {
    fn list(&self, config_dir: Option<&str>) -> AppResult<Vec<AccountConnector>>;
    fn login(&self, config_dir: Option<&str>, name: &str) -> AppResult<()>;
    fn logout(&self, config_dir: Option<&str>, name: &str) -> AppResult<()>;
}

/// Conectores no Antigravity (Gemini), que só lê arquivos globais: o Lume mescla os dele ali.
pub trait AntigravityMcp: Send + Sync {
    /// O Antigravity está neste computador.
    fn installed(&self) -> bool;
    /// Grava os servidores do Lume e as regras que liberam as ferramentas deles.
    fn sync(&self, servers: &[McpServer], allow: &[String]) -> AppResult<()>;
    /// Se o servidor remoto já tem login no Antigravity; `None` quando não dá para saber.
    fn linked(&self, server: &McpServer) -> Option<bool>;
}

/// Login dos servidores remotos no Codex (ChatGPT), por perfil de conta.
#[async_trait]
pub trait CodexMcp: Send + Sync {
    /// O Codex está neste computador.
    fn installed(&self) -> bool;
    /// Abre o login do servidor no navegador e espera a conclusão.
    async fn login(&self, config_dir: Option<&str>, server: &McpServer) -> AppResult<()>;
    /// Se o servidor já tem login nesse perfil; `None` quando não dá para saber.
    async fn linked(&self, config_dir: Option<&str>, server: &McpServer) -> Option<bool>;
}

/// Conectores já configurados em outro aplicativo deste computador: (nome, configuração JSON).
pub trait ConnectorSource: Send + Sync {
    fn servers(&self) -> Vec<(String, String)>;
}

/// Gasto de cada turno ao longo do tempo.
pub trait UsageLog: Send + Sync {
    fn usage_since(&self, since: i64) -> AppResult<Vec<crate::domain::usage::UsageEntry>>;
    /// Trocas de conta a partir de `since`.
    fn switches_since(&self, since: i64) -> AppResult<i64>;
}

pub trait SwitchLog: Send + Sync {
    fn record(&self, from_name: &str, to_name: &str, conversation_title: &str) -> AppResult<()>;
    fn recent(&self) -> AppResult<Vec<Switch>>;
}

pub trait Settings: Send + Sync {
    /// Configuração booleana; ausente vale `default`.
    fn flag(&self, key: &str, default: bool) -> bool;
    fn set_flag(&self, key: &str, value: bool) -> AppResult<()>;
    /// Configurações cujo nome começa com o prefixo: (nome, valor).
    fn flags_with_prefix(&self, prefix: &str) -> AppResult<Vec<(String, bool)>>;
    /// Configuração de texto; `None` quando nunca foi gravada.
    fn text(&self, key: &str) -> Option<String>;
    fn set_text(&self, key: &str, value: &str) -> AppResult<()>;
}

/// Ouvinte dos eventos emitidos durante um turno.
pub type TurnListener<'a> = &'a mut (dyn for<'e> FnMut(&'e TurnEvent) + Send);

/// Executa um turno de conversa em nome de uma conta.
#[async_trait]
pub trait ChatEngine: Send + Sync {
    async fn run_turn(
        &self,
        request: &TurnRequest,
        control: &mut TurnControl,
        on_event: TurnListener<'_>,
    ) -> TurnEnd;
}

/// Modelos que o CLI de um serviço aceita. `config_dir` é o perfil da conta consultada:
/// sem login, o Claude Code informa só os apelidos.
#[async_trait]
pub trait ModelCatalog: Send + Sync {
    async fn models(&self, provider: Provider, config_dir: Option<&str>) -> AppResult<Vec<ModelOption>>;
}

/// Consulta o uso atual de uma conta junto ao provedor, sem uma conversa.
#[async_trait]
pub trait UsageProbe: Send + Sync {
    async fn usage(&self, provider: Provider, config_dir: Option<&str>) -> AppResult<RateInfo>;

    /// Todos os limites da conta, inclusive os semanais por modelo. Quem só conhece
    /// as duas janelas do turno devolve apenas sessão e semana.
    async fn limits(&self, provider: Provider, config_dir: Option<&str>) -> AppResult<Vec<UsageLimit>> {
        let rate = self.usage(provider, config_dir).await?;
        Ok(UsageLimit::from_windows(rate.util_5h, rate.resets_5h, rate.util_7d, rate.resets_7d))
    }
}

/// Login e identidade das contas junto ao provedor.
#[async_trait]
pub trait AccountGateway: Send + Sync {
    /// O CLI que atende este tipo de conta está instalado neste computador.
    fn installed(&self, provider: Provider) -> bool;
    /// Cria o perfil isolado de uma conta e devolve o diretório de configuração.
    /// Falha quando o CLI do tipo só aceita o login do computador.
    fn prepare_profile(&self, provider: Provider, account_id: &str) -> AppResult<String>;
    fn discard_profile(&self, provider: Provider, config_dir: &str);
    async fn identity(&self, provider: Provider, config_dir: Option<&str>) -> Identity;
    async fn login(&self, provider: Provider, config_dir: &str) -> AppResult<Identity>;
}

pub trait HistoryIndex: Send + Sync {
    /// Indexa o que mudou e devolve quantas sessões foram atualizadas.
    fn reindex(&self, progress: &mut dyn FnMut(usize, usize)) -> usize;
    fn status(&self) -> HistoryStatus;
    fn search(&self, text: &str, limit: usize, exclude_session: Option<&str>) -> Vec<Snippet>;
    fn list(&self, query: &str, limit: i64) -> Vec<HistSession>;
    fn load(&self, session_id: &str) -> Option<ImportedSession>;
}

/// Saída de eventos para a interface.
pub trait EventSink: Send + Sync {
    fn chat(&self, conversation_id: &str, event: ChatEvent);
    fn accounts_changed(&self);
    fn history_progress(&self, done: usize, total: usize);
    /// Bytes que um terminal produziu.
    fn terminal_output(&self, terminal_id: &str, data: &[u8]);
    /// Uma execução da esteira (ou uma etapa dela) mudou.
    fn pipeline_changed(&self, run: &PipelineRun);
    /// Aviso do sistema avulso (com a janela em segundo plano); `key` agrupa os avisos repetidos.
    fn notify(&self, _key: &str, _title: &str, _body: &str) {}
}

/// Recebe os bytes que um terminal produz.
pub type TerminalOutput = Box<dyn Fn(&[u8]) + Send>;

/// Terminais interativos (pseudo-TTY) com o shell do usuário.
pub trait TerminalPort: Send + Sync {
    /// Abre um terminal na pasta; `on_output` recebe o que ele produz até fechar.
    fn open(&self, id: &str, cwd: &str, cols: u16, rows: u16, on_output: TerminalOutput) -> AppResult<()>;
    fn write(&self, id: &str, data: &[u8]) -> AppResult<()>;
    fn resize(&self, id: &str, cols: u16, rows: u16) -> AppResult<()>;
    fn close(&self, id: &str);
}

pub trait Clock: Send + Sync {
    fn now(&self) -> i64;
}

pub trait IdGenerator: Send + Sync {
    fn new_id(&self) -> String;
}
