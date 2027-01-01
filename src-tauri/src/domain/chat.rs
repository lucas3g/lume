//! Conversas, mensagens e o ciclo de um turno com o modelo.

use serde::Serialize;
use super::account::Provider;

pub const ROLE_USER: &str = "user";
/// Marca o trecho que o aplicativo põe na frente da mensagem do usuário (ex.: instruções
/// atualizadas). Não é do usuário: a leitura do histórico o descarta.
pub const APP_NOTE_OPEN: &str = "<lume-aviso>";
pub const APP_NOTE_CLOSE: &str = "</lume-aviso>";

/// A mensagem sem os trechos do aplicativo na frente (uma sessão retomada pelo time do chat leva dois).
pub fn without_app_note(text: &str) -> &str {
    match text.trim_start().strip_prefix(APP_NOTE_OPEN).and_then(|rest| rest.split_once(APP_NOTE_CLOSE)) {
        Some((_, user)) => without_app_note(user.trim_start()),
        None => text,
    }
}
pub const ROLE_ASSISTANT: &str = "assistant";
/// Aviso do próprio app dentro da conversa (ex.: troca de conta).
pub const ROLE_NOTICE: &str = "notice";
/// Uso de ferramenta registrado na conversa (conteúdo em JSON, ver `tool_message`).
pub const ROLE_TOOL: &str = "tool";

/// Conversa comum: consulta liberada; ler fora da pasta de trabalho, rodar comandos e editar pedem autorização.
pub const KIND_CHAT: &str = "chat";
/// Sessão de agente: trabalha em uma pasta e pede aprovação para agir.
pub const KIND_AGENT: &str = "agent";

const MAX_TOOL_OUTPUT_CHARS: usize = 4000;

/// Níveis de esforço de raciocínio aceitos pelo provedor, do menor para o maior.
pub const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// Modos de permissão de uma sessão de agente.
/// `auto`: o provedor decide quando perguntar; `manual`: sempre pergunta antes de alterar;
/// `acceptEdits`: edições de arquivo passam direto; `plan`: planeja antes de alterar;
/// `bypassPermissions`: nada é perguntado.
pub const PERMISSION_MODES: [&str; 5] = ["auto", "manual", "acceptEdits", "plan", "bypassPermissions"];
pub const DEFAULT_PERMISSION_MODE: &str = "auto";

#[derive(Debug, Clone, Serialize)]
pub struct Conversation {
    pub id: String,
    pub title: String,
    pub cli_session_id: Option<String>,
    /// Serviço em que a sessão acima existe; conta de outro tipo não consegue retomá-la.
    pub session_provider: Provider,
    pub model: String,
    pub cwd: String,
    pub agent_id: Option<String>,
    pub project_id: Option<String>,
    pub kind: String,
    /// Ferramentas que o usuário liberou de vez nesta conversa.
    pub allowed_tools: Vec<String>,
    /// Percentual do contexto do modelo ocupado no último turno.
    pub context_percent: Option<i64>,
    pub updated_at: i64,
    pub effort: String,
    pub permission_mode: String,
    /// Modelo da conversa nos serviços que não são o Claude ("chatgpt", "gemini"); sem
    /// entrada, o CLI do serviço escolhe. O da conversa (`model`) é o do Claude.
    pub provider_models: std::collections::BTreeMap<String, String>,
}

impl Conversation {
    pub fn is_agent(&self) -> bool {
        self.kind == KIND_AGENT
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Message {
    pub id: i64,
    pub role: String,
    pub content: String,
    pub account_id: Option<String>,
    pub meta: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Switch {
    pub at: i64,
    pub from_name: String,
    pub to_name: String,
    pub conversation_title: String,
}

/// Tokens que um turno gastou, somados entre os modelos (os subagentes entram) e entre as
/// tentativas (a troca de conta no meio do turno é outro processo, com o próprio resultado).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, serde::Deserialize)]
pub struct TokenUsage {
    /// Entrada nova: nem lida do cache nem gravada nele.
    pub input: u64,
    pub output: u64,
    /// Entrada lida do cache (a mais barata).
    pub cache_read: u64,
    /// Entrada gravada no cache (um pouco mais cara que a nova).
    pub cache_write: u64,
    /// Custo equivalente na API, quando o provedor informa (o Claude informa; o Codex, não).
    pub cost_usd: Option<f64>,
    /// Parte dos tokens veio sem preço (do Codex, ou de um turno interrompido antes do resultado):
    /// o custo, se houver, não cobre tudo.
    #[serde(default)]
    pub unpriced: bool,
}

impl TokenUsage {
    pub fn add(&mut self, other: &TokenUsage) {
        self.unpriced = self.lacks_price() || other.lacks_price();
        self.input += other.input;
        self.output += other.output;
        self.cache_read += other.cache_read;
        self.cache_write += other.cache_write;
        self.cost_usd = match (self.cost_usd, other.cost_usd) {
            (None, None) => None,
            (a, b) => Some(a.unwrap_or(0.0) + b.unwrap_or(0.0)),
        };
    }

    /// O que este total acumulado tem a mais que um anterior do mesmo processo ou sessão.
    pub fn since(&self, earlier: &TokenUsage) -> TokenUsage {
        TokenUsage {
            input: self.input.saturating_sub(earlier.input),
            output: self.output.saturating_sub(earlier.output),
            cache_read: self.cache_read.saturating_sub(earlier.cache_read),
            cache_write: self.cache_write.saturating_sub(earlier.cache_write),
            cost_usd: match (self.cost_usd, earlier.cost_usd) {
                (Some(now), Some(before)) => Some((now - before).max(0.0)),
                (now, _) => now,
            },
            unpriced: self.unpriced,
        }
    }

    /// Todos os tokens processados: entrada (nova e do cache) e saída.
    pub fn total(&self) -> u64 {
        self.input + self.output + self.cache_read + self.cache_write
    }

    /// Há tokens sem preço: o custo, se houver, é parcial.
    fn lacks_price(&self) -> bool {
        self.unpriced || (self.total() > 0 && self.cost_usd.is_none())
    }
}

#[cfg(test)]
mod usage_tests {
    use super::TokenUsage;

    fn usage(input: u64, cost_usd: Option<f64>) -> TokenUsage {
        TokenUsage { input, cost_usd, ..Default::default() }
    }

    #[test]
    fn cost_is_partial_when_some_tokens_came_without_price() {
        let mut total = TokenUsage::default();
        total.add(&usage(10, Some(1.0)));
        assert!(!total.unpriced, "começar do zero não deixa o custo parcial");
        total.add(&usage(5, None));
        assert_eq!((total.input, total.cost_usd, total.unpriced), (15, Some(1.0), true));
        let mut codex_only = TokenUsage::default();
        codex_only.add(&usage(5, None));
        assert_eq!(codex_only.cost_usd, None);
    }

    #[test]
    fn since_is_what_a_running_total_grew() {
        let grown = usage(150, Some(1.5)).since(&usage(100, Some(1.0)));
        assert_eq!((grown.input, grown.cost_usd), (50, Some(0.5)));
        assert_eq!(usage(150, Some(1.5)).since(&usage(100, None)).cost_usd, Some(1.5), "o que antes não tinha preço não desconta");
    }
}

/// Situação do limite de uso informada pelo provedor durante um turno.
#[derive(Debug, Clone, PartialEq)]
pub struct RateInfo {
    pub status: String,
    pub resets_at: Option<i64>,
    pub util_5h: Option<f64>,
    pub util_7d: Option<f64>,
    pub resets_5h: Option<i64>,
    pub resets_7d: Option<i64>,
}

impl RateInfo {
    /// O provedor reporta "allowed" / "allowed_warning" enquanto há cota.
    pub fn is_limited(&self) -> bool {
        !self.status.starts_with("allowed")
    }
}

/// Ferramenta do Claude Code que publica e lê artifacts (inclusive os designs do Claude Design).
/// Liberá-la num turno também a liga no CLI, que sem tela não a oferece por padrão.
pub const ARTIFACT_TOOL: &str = "Artifact";

/// Chamada do Artifact que só consulta (tipos, leitura, lista, abrir) e não cria nem altera nada na conta.
pub fn artifact_reads_only(input: &str) -> bool {
    let input: serde_json::Value = serde_json::from_str(input).unwrap_or(serde_json::Value::Null);
    matches!(input["action"].as_str(), Some("quickstart" | "read" | "list" | "open"))
}

/// Marca (nas configurações, com o id da conversa) da conversa que usa o Claude Design: a etapa do Designer.
pub const ARTIFACTS_PREFIX: &str = "artifacts:";

/// Marca (nas configurações, com o id da conversa) da conversa que roda sem os conectores da conta do
/// claude.ai (Atlassian, Gmail...): os nomes e as instruções deles entrariam em toda chamada ao modelo.
pub const NO_ACCOUNT_CONNECTORS_PREFIX: &str = "sem_conectores_da_conta:";

/// Marca (nas configurações, com o id da conversa, valendo o papel) da conversa em que uma etapa da
/// esteira está rodando: o turno leva só as ferramentas do papel e nenhum contexto da conversa comum
/// (trechos do histórico, guia de html).
pub const PIPELINE_STAGE_PREFIX: &str = "etapa_da_esteira:";

#[derive(Debug, Clone, PartialEq)]
pub enum TurnEvent {
    Session(String),
    /// O que o provedor carregou para o turno: skills disponíveis e conectores (nome, situação).
    Environment {
        skills: Vec<String>,
        connectors: Vec<(String, String)>,
        /// Ferramentas que o CLI oferece neste turno.
        tools: Vec<String>,
    },
    Delta(String),
    Thinking(String),
    /// Texto produzido por um subagente, para acompanhar o andamento.
    SubagentDelta(String),
    /// A resposta terminou, mas subagentes em segundo plano seguem trabalhando no mesmo
    /// processo, que continua aceitando mensagens do usuário.
    AwaitingBackground,
    /// Passo de um subagente; `parent` é o id da chamada da ferramenta que o criou.
    Subagent {
        parent: String,
        step: SubagentStep,
    },
    Tool(String),
    /// A chamada de ferramenta virou uma tarefa (ex.: comando do terminal) que pode ir para segundo plano;
    /// `true` quando ela já começou em segundo plano.
    ToolTask(String, bool),
    /// Chamada de ferramenta completa; `input` é o JSON dos argumentos.
    ToolCall {
        id: String,
        name: String,
        input: String,
    },
    ToolResult {
        id: String,
        output: String,
        is_error: bool,
    },
    /// O provedor pede autorização para usar uma ferramenta.
    Permission {
        request_id: String,
        tool: String,
        input: String,
        description: String,
    },
    /// O provedor desistiu de um pedido de autorização (ex.: a chamada foi interrompida): não espera mais a resposta.
    PermissionCancelled(String),
    Rate(RateInfo),
    /// O provedor leu uma mensagem do usuário (eco com o identificador dela).
    UserRead(String),
    /// Tokens ocupados no contexto ao fim do turno e o tamanho da janela do modelo.
    Context {
        used_tokens: u64,
        window_tokens: u64,
    },
    /// Tokens gastos pelo processo até aqui, com o custo (acumulado do processo, não só desta resposta).
    Spent(TokenUsage),
    /// Tokens de uma chamada ao modelo, ao terminar; não tem custo. Conta o que um processo
    /// interrompido antes do resultado gastou.
    Call(TokenUsage),
    /// Erro de API anexado a uma mensagem do assistente (ex.: "rate_limit").
    ApiError(String),
    Result {
        is_error: bool,
        text: String,
        session_id: Option<String>,
        /// Resposta do CLI a um aviso de tarefa em segundo plano, não à mensagem do usuário (ex.: ao
        /// retomar uma sessão, o aviso de um agente que a sessão anterior deixou parado).
        from_task: bool,
    },
}

/// O que é preciso para executar um turno em nome de uma conta.
#[derive(Debug, Clone)]
pub struct TurnRequest {
    /// Tipo da conta: decide qual CLI executa o turno.
    pub provider: Provider,
    pub config_dir: Option<String>,
    pub cwd: String,
    pub model: String,
    pub resume: Option<String>,
    pub prompt: String,
    pub attachments: Vec<Attachment>,
    pub extra_system: Option<String>,
    /// Ferramentas internas disponíveis (lista separada por vírgula ou "default").
    pub tools: String,
    pub effort: String,
    pub permission_mode: String,
    /// Pede autorização ao usuário para o que não estiver liberado.
    pub interactive: bool,
    pub denied_skills: Vec<String>,
    /// Regras de permissão que bloqueiam ferramentas inteiras (ex.: `mcp__servidor`).
    pub denied_tools: Vec<String>,
    /// Configuração MCP (JSON) dos conectores ligados.
    pub mcp_config: Option<String>,
    /// Regras que liberam as ferramentas dos conectores.
    pub allowed_tools: Vec<String>,
    /// Pastas que o assistente pode ler além da de trabalho (ex.: o conhecimento do projeto).
    pub read_dirs: Vec<String>,
    /// Conectores para o ChatGPT (o Codex os recebe a cada turno); o Claude usa `mcp_config`.
    pub mcp_servers: Vec<crate::domain::mcp::McpServer>,
    /// Liga a ferramenta de artifacts (Claude Design) no CLI, que sem tela não a oferece; o turno para
    /// com aviso se ela não vier.
    pub artifacts: bool,
    /// Oferece o Claude Design (a ferramenta de artifacts) sem exigi-lo: o turno segue mesmo se o
    /// CLI não o trouxer.
    pub design: bool,
    /// Carrega os conectores da conta do claude.ai. Desligados, saem do contexto de toda chamada;
    /// os conectores locais e os do projeto continuam.
    pub account_connectors: bool,
    /// Deixa o CLI rodar agentes e comandos em segundo plano. Desligado (etapas da esteira), o turno
    /// termina com a resposta final: ninguém fica esperando agente depois dela.
    pub background_tasks: bool,
    /// Conversa comum (não sessão de agente): o Codex, que não pede autorização, a roda só lendo.
    pub chat: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TurnEnd {
    Done { session_id: Option<String>, text: String },
    Limited { resets_at: Option<i64> },
    AuthError(String),
    Failed(String),
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AttachmentKind {
    Text,
    Image,
    Pdf,
    /// Grande demais (ou binário, como uma planilha) para ir junto da mensagem:
    /// segue só o caminho, e a IA lê o arquivo por partes com as próprias ferramentas.
    Reference,
}

/// Mensagem que o usuário mandou durante um turno em andamento, para o agente ler
/// assim que puder (entre um passo e outro) sem interromper o que está fazendo.
#[derive(Debug, Clone, PartialEq)]
pub struct Injection {
    /// Identificador que o provedor devolve quando a mensagem é lida.
    pub id: String,
    pub prompt: String,
    pub attachments: Vec<Attachment>,
}

/// Arquivo enviado junto com a mensagem.
#[derive(Debug, Clone, PartialEq)]
pub struct Attachment {
    pub name: String,
    pub kind: AttachmentKind,
    pub media_type: String,
    /// Conteúdo: o próprio texto, base64 para imagens e PDFs, ou o caminho do arquivo (`Reference`).
    pub data: String,
}

/// O aviso que substitui o conteúdo de um anexo grande demais para ir junto da mensagem.
pub fn reference_note(attachment: &Attachment) -> String {
    format!(
        "Arquivo anexado — {}: grande demais para ir junto da mensagem; está em {}. \
         Leia-o com suas ferramentas, por partes (PDF por intervalos de páginas; planilhas e outros binários com um script).",
        attachment.name, attachment.data
    )
}

#[cfg(test)]
impl Attachment {
    pub fn text(name: &str, content: &str) -> Attachment {
        Attachment { name: name.into(), kind: AttachmentKind::Text, media_type: "text/plain".into(), data: content.into() }
    }
}

/// Ferramenta com que o agente faz perguntas ao usuário; a resposta vai nos próprios argumentos.
pub const TOOL_ASK: &str = "AskUserQuestion";
/// Ferramenta com que o agente pede aprovação do plano antes de agir.
pub const TOOL_EXIT_PLAN: &str = "ExitPlanMode";

/// Resposta do usuário a um pedido de autorização.
#[derive(Debug, Clone, PartialEq)]
pub struct PermissionDecision {
    pub request_id: String,
    pub allow: bool,
    /// Respostas às perguntas do agente (pergunta → opção escolhida).
    pub answers: Vec<(String, String)>,
    /// Modo de permissão que a sessão passa a usar ao aprovar um plano.
    pub next_mode: Option<String>,
    /// Ao recusar, o que o usuário quer diferente (ex.: ajustes no plano); vai ao agente no lugar do aviso padrão.
    pub feedback: Option<String>,
}

impl PermissionDecision {
    pub fn new(request_id: &str, allow: bool) -> PermissionDecision {
        PermissionDecision { request_id: request_id.into(), allow, answers: vec![], next_mode: None, feedback: None }
    }
}

/// Pedidos que só o usuário pode responder: nunca são liberados "para sempre".
pub fn needs_user(tool: &str) -> bool {
    tool == TOOL_ASK || tool == TOOL_EXIT_PLAN
}

/// Tamanho máximo da transcrição enviada como contexto de uma conversa ramificada.
const MAX_TRANSCRIPT_CHARS: usize = 60_000;

/// Texto anexado ao prompt de sistema quando a conversa não tem sessão do
/// provedor (ramo de outra conversa, ou importada): o diálogo até aqui.
/// Fica com o fim da conversa se ela não couber inteira.
pub fn transcript_prompt(messages: &[Message]) -> Option<String> {
    let mut lines: Vec<String> = messages
        .iter()
        .filter_map(|m| match m.role.as_str() {
            ROLE_USER => Some(format!("Usuário: {}", m.content.trim())),
            ROLE_ASSISTANT => Some(format!("Assistente: {}", m.content.trim())),
            ROLE_TOOL => serde_json::from_str::<serde_json::Value>(&m.content)
                .ok()
                .and_then(|v| v["name"].as_str().map(|n| format!("[o assistente usou a ferramenta {n}]"))),
            _ => None,
        })
        .collect();
    if lines.is_empty() {
        return None;
    }
    let mut total: usize = lines.iter().map(|l| l.chars().count() + 2).sum();
    while total > MAX_TRANSCRIPT_CHARS && lines.len() > 1 {
        total -= lines.remove(0).chars().count() + 2;
    }
    Some(format!(
        "A conversa a seguir já aconteceu entre o usuário e você; continue a partir dela como se lembrasse de tudo.\n\n{}",
        lines.join("\n\n")
    ))
}

/// O que um subagente fez, passo a passo, para acompanhar o trabalho dele.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SubagentStep {
    Started {
        description: String,
        agent_type: String,
        prompt: String,
        background: bool,
    },
    /// Resumo do que ele está fazendo agora (ex.: "Lendo a.txt").
    Progress { description: String },
    Text { text: String },
    /// `input` é o JSON dos argumentos.
    ToolCall { id: String, name: String, input: String },
    ToolResult { id: String, output: String, is_error: bool },
    /// Fim do trabalho: "completed", "failed", "stopped"…
    Finished { status: String, summary: String },
}

impl SubagentStep {
    /// O passo com textos longos encurtados, para enviar à interface e gravar.
    pub fn truncated(&self) -> SubagentStep {
        let mut step = self.clone();
        if let SubagentStep::ToolResult { output, .. } = &mut step {
            *output = truncate_output(output);
        }
        step
    }

    /// O passo em JSON, como é gravado (chame sobre o passo já encurtado).
    pub fn to_record(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
}

fn truncate_output(text: &str) -> String {
    match text.char_indices().nth(MAX_TOOL_OUTPUT_CHARS) {
        Some((cut, _)) => format!("{}…", &text[..cut]),
        None => text.to_owned(),
    }
}

/// Conteúdo de uma mensagem de ferramenta: o que foi chamado e o que voltou.
/// O `id` da chamada liga a mensagem ao trabalho de um subagente.
pub fn tool_message(id: &str, name: &str, input: &str, output: Option<&str>, is_error: bool) -> String {
    let input: serde_json::Value = serde_json::from_str(input).unwrap_or(serde_json::Value::Null);
    let output = output.map(truncate_output);
    serde_json::json!({ "id": id, "name": name, "input": input, "output": output, "is_error": is_error }).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(role: &str, content: &str) -> Message {
        Message { id: 1, role: role.into(), content: content.into(), account_id: None, meta: None, created_at: 0 }
    }

    #[test]
    fn transcript_keeps_dialogue_and_names_tools() {
        let messages = [
            message(ROLE_USER, "Oi"),
            message(ROLE_NOTICE, "troca de conta"),
            message(ROLE_TOOL, &tool_message("t1", "Read", "{}", Some("x"), false)),
            message(ROLE_ASSISTANT, "Olá!"),
        ];
        let text = transcript_prompt(&messages).unwrap();
        assert!(text.contains("Usuário: Oi\n\n[o assistente usou a ferramenta Read]\n\nAssistente: Olá!"));
        assert!(!text.contains("troca de conta"));
        assert_eq!(transcript_prompt(&[message(ROLE_NOTICE, "x")]), None);

        let long: Vec<Message> = (0..5).map(|i| message(ROLE_USER, &format!("{i}{}", "x".repeat(20_000)))).collect();
        let text = transcript_prompt(&long).unwrap();
        assert!(!text.contains("Usuário: 0") && text.contains("Usuário: 4"), "fica com o fim da conversa");
    }

    #[test]
    fn tool_message_keeps_input_as_json_and_truncates_output() {
        let long = "x".repeat(MAX_TOOL_OUTPUT_CHARS + 10);
        let v: serde_json::Value =
            serde_json::from_str(&tool_message("t1", "Bash", r#"{"command":"ls"}"#, Some(&long), false)).unwrap();
        assert_eq!(v["name"], "Bash");
        assert_eq!(v["id"], "t1");
        assert_eq!(v["input"]["command"], "ls");
        assert_eq!(v["output"].as_str().unwrap().chars().count(), MAX_TOOL_OUTPUT_CHARS + 1);
        let pending: serde_json::Value = serde_json::from_str(&tool_message("t2", "Edit", "{}", None, false)).unwrap();
        assert!(pending["output"].is_null());
    }

    #[test]
    fn only_artifact_queries_are_read_only() {
        for action in ["quickstart", "read", "list", "open"] {
            assert!(artifact_reads_only(&format!(r#"{{"action":"{action}"}}"#)), "{action}");
        }
        for input in [r#"{"action":"publish"}"#, r#"{"action":"delete"}"#, r#"{"action":"pin"}"#, r#"{"file_path":"a.html"}"#, "lixo"] {
            assert!(!artifact_reads_only(input), "{input}");
        }
    }
}
