//! Resposta rápida a uma mensagem mandada enquanto o agente trabalha: um pedido avulso ao modelo lê a
//! conversa e o que está rodando agora e responde na hora, sem interromper o turno. O modelo também diz
//! se a mensagem precisa chegar ao agente (um pedido ou uma correção) ou se basta a resposta (como está indo?).

use super::{
    draft_agent::{one_shot, OneShot},
    ports::{AccountRepository, ChatEngine, Clock, ConversationRepository},
    AppError, AppResult,
};
use crate::domain::chat::{Message, ROLE_ASSISTANT, ROLE_TOOL, ROLE_USER};
use serde_json::Value;
use std::sync::Arc;

/// Registro das mensagens gravadas pela resposta rápida.
pub const ASIDE_META: &str = r#"{"aside":true}"#;

/// A mensagem foi gravada pela resposta rápida (a pergunta ou a resposta).
pub fn is_aside(meta: Option<&str>) -> bool {
    meta.and_then(|m| serde_json::from_str::<Value>(m).ok()).is_some_and(|v| v["aside"] == true)
}
/// Quanto da conversa vai como contexto: as mensagens mais novas, até este tamanho.
const MAX_CONTEXT_CHARS: usize = 20_000;
const MAX_MESSAGE_CHARS: usize = 1_500;
const MAX_TOOL_CHARS: usize = 160;

pub struct QuickReply {
    pub engine: Arc<dyn ChatEngine>,
    pub accounts: Arc<dyn AccountRepository>,
    pub conversations: Arc<dyn ConversationRepository>,
    pub clock: Arc<dyn Clock>,
    /// Pasta neutra em que o pedido roda.
    pub chat_dir: String,
}

/// A resposta e se a mensagem também vai para o agente que está trabalhando.
#[derive(Debug, PartialEq)]
pub struct Aside {
    pub reply: String,
    pub forward: bool,
}

fn system_prompt() -> String {
    "Você é o assistente desta conversa e está no meio de uma tarefa para o usuário. Enquanto o trabalho segue, \
     ele mandou uma mensagem. Responda já, sem interromper a tarefa: aqui você não usa ferramentas nem muda nada; \
     o trabalho continua em outro processo. Use a conversa e o que está rodando agora para dizer como está indo, o \
     que já foi feito e o que falta. Não invente progresso que não aparece na conversa. Seja breve (de 1 a 4 frases), \
     em primeira pessoa e no idioma do usuário.\n\
     Decida também se a mensagem precisa chegar à tarefa em andamento: `forward` é true quando ela pede algo, \
     corrige, acrescenta um requisito, responde a uma pergunta feita na conversa ou muda o rumo do trabalho; false \
     quando é só uma pergunta sobre o andamento ou um comentário que não muda o trabalho. Com `forward` true, diga \
     que vai levar isso em conta na tarefa, sem dizer que já foi feito.\n\
     Responda apenas com JSON, sem texto em volta: {\"reply\": \"...\", \"forward\": true}."
        .into()
}

fn clip(text: &str, max: usize) -> String {
    let text = text.trim();
    match text.char_indices().nth(max) {
        Some((cut, _)) => format!("{}…", &text[..cut]),
        None => text.to_owned(),
    }
}

/// Uma linha da conversa para o contexto; ferramentas viram o nome e o alvo (comando, arquivo).
fn line(m: &Message) -> Option<String> {
    match m.role.as_str() {
        ROLE_USER => Some(format!("Usuário: {}", clip(&m.content, MAX_MESSAGE_CHARS))),
        ROLE_ASSISTANT => Some(format!("Assistente: {}", clip(&m.content, MAX_MESSAGE_CHARS))),
        ROLE_TOOL => {
            let v: Value = serde_json::from_str(&m.content).ok()?;
            let name = v["name"].as_str()?;
            let input = &v["input"];
            let target = ["description", "command", "file_path", "path", "pattern", "url"]
                .iter()
                .find_map(|k| input[*k].as_str())
                .map(|t| format!(": {}", clip(t, MAX_TOOL_CHARS)))
                .unwrap_or_default();
            Some(format!("[ferramenta {name}{target}]"))
        }
        _ => None,
    }
}

/// O pedido: o fim da conversa, o que está rodando agora e a mensagem nova.
fn prompt(messages: &[Message], now: &str, question: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut total = 0;
    for l in messages.iter().rev().filter_map(line) {
        total += l.chars().count() + 1;
        if total > MAX_CONTEXT_CHARS && !lines.is_empty() {
            break;
        }
        lines.push(l);
    }
    lines.reverse();
    let now = if now.trim().is_empty() { "(nada informado)" } else { now.trim() };
    format!(
        "Conversa até aqui (o mais novo por último):\n{}\n\nRodando agora:\n{now}\n\nMensagem nova do usuário:\n{}",
        lines.join("\n"),
        question.trim()
    )
}

fn parse(reply: &str) -> Option<Aside> {
    let (start, end) = (reply.find('{')?, reply.rfind('}')?);
    let v: Value = serde_json::from_str(reply.get(start..=end)?).ok()?;
    let text = v["reply"].as_str().map(str::trim).filter(|r| !r.is_empty())?;
    Some(Aside { reply: text.to_owned(), forward: v["forward"].as_bool().unwrap_or(true) })
}

impl QuickReply {
    /// Responde sem gravar nada; quem chama grava com `record` depois de saber se a mensagem chegou ao agente.
    /// `now`: o que o agente está fazendo neste momento (ferramentas rodando, texto em andamento).
    pub async fn answer(&self, conversation_id: &str, question: &str, now: &str) -> AppResult<Aside> {
        let question = question.trim();
        if question.is_empty() {
            return Err(AppError("Escreva a mensagem.".into()));
        }
        let messages = self.conversations.messages(conversation_id)?;
        let text = one_shot(
            OneShot { engine: &*self.engine, accounts: &*self.accounts, clock: &*self.clock, chat_dir: &self.chat_dir },
            prompt(&messages, now, question),
            vec![],
            system_prompt(),
            false,
        )
        .await?;
        parse(&text).ok_or_else(|| AppError("O modelo não devolveu uma resposta válida.".into()))
    }

    /// Grava a resposta na conversa. `with_question`: grava antes a mensagem do usuário; sem ela (um pedido
    /// que vai ao agente só depois, como mensagem normal, e será gravado então), a resposta cita a pergunta.
    pub fn record(&self, conversation_id: &str, question: &str, aside: &Aside, with_question: bool) -> AppResult<()> {
        let question = question.trim();
        let reply_meta = if with_question {
            self.conversations.add_message(conversation_id, ROLE_USER, question, None, Some(ASIDE_META))?;
            ASIDE_META.to_owned()
        } else {
            serde_json::json!({ "aside": true, "question": question }).to_string()
        };
        self.conversations.add_message(conversation_id, ROLE_ASSISTANT, &aside.reply, None, Some(&reply_meta))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::fakes::*;
    use crate::domain::{account::sample, chat::TurnEnd};

    fn quick(world: &World, answer: &'static str) -> QuickReply {
        let engine = ScriptedEngine::new(move |req, _| {
            assert!(req.tools.is_empty() && !req.interactive);
            assert!(req.prompt.contains("[ferramenta Bash: Rodar os testes]"));
            assert!(req.prompt.contains("Rodando agora:\nRodar os testes (47s)"));
            assert!(req.prompt.ends_with("Mensagem nova do usuário:\ncomo está indo?"));
            (vec![], TurnEnd::Done { session_id: None, text: answer.into() })
        });
        QuickReply {
            engine: Arc::new(engine),
            accounts: world.store.clone(),
            conversations: world.store.clone(),
            clock: Arc::new(FixedClock(0)),
            chat_dir: "/tmp".into(),
        }
    }

    fn seed(world: &World) {
        let c = &*world.store as &dyn ConversationRepository;
        c.add_message("c1", ROLE_USER, "rode os testes", None, None).unwrap();
        let tool = crate::domain::chat::tool_message("t1", "Bash", r#"{"command":"pnpm test","description":"Rodar os testes"}"#, None, false);
        c.add_message("c1", ROLE_TOOL, &tool, None, None).unwrap();
    }

    #[tokio::test]
    async fn answers_from_the_conversation_and_records_both_messages() {
        let world = World::with_accounts(vec![sample("a", 1)]);
        seed(&world);
        let uc = quick(&world, "Ok: {\"reply\": \"Os testes estão rodando há 47s.\", \"forward\": false}");
        let aside = uc.answer("c1", " como está indo? ", "Rodar os testes (47s)").await.unwrap();
        assert_eq!(aside, Aside { reply: "Os testes estão rodando há 47s.".into(), forward: false });
        assert_eq!(ConversationRepository::messages(&*world.store, "c1").unwrap().len(), 2);
        uc.record("c1", " como está indo? ", &aside, true).unwrap();
        let messages = ConversationRepository::messages(&*world.store, "c1").unwrap();
        let last: Vec<_> = messages[2..].iter().map(|m| (m.role.as_str(), m.content.as_str(), m.meta.as_deref())).collect();
        assert_eq!(last, vec![("user", "como está indo?", Some(ASIDE_META)), ("assistant", "Os testes estão rodando há 47s.", Some(ASIDE_META))]);
    }

    #[tokio::test]
    async fn without_the_question_the_reply_quotes_it() {
        let world = World::with_accounts(vec![sample("a", 1)]);
        seed(&world);
        let uc = quick(&world, "{}");
        let aside = Aside { reply: "Vou incluir o rodapé.".into(), forward: true };
        uc.record("c1", "inclua um rodapé", &aside, false).unwrap();
        let messages = ConversationRepository::messages(&*world.store, "c1").unwrap();
        assert_eq!(messages.len(), 3);
        let meta = messages[2].meta.as_deref();
        assert!(is_aside(meta) && meta.unwrap().contains("inclua um rodapé"));
        assert!(!is_aside(None) && !is_aside(Some("{}")));
    }

    #[tokio::test]
    async fn fails_when_the_reply_is_not_valid() {
        let world = World::with_accounts(vec![sample("a", 1)]);
        seed(&world);
        let uc = quick(&world, "não sei");
        assert!(uc.answer("c1", "como está indo?", "Rodar os testes (47s)").await.is_err());
    }

    #[test]
    fn forwards_when_the_model_does_not_say() {
        assert_eq!(parse(r#"{"reply":"Vou incluir o rodapé."}"#), Some(Aside { reply: "Vou incluir o rodapé.".into(), forward: true }));
        assert_eq!(parse(r#"{"reply":"  ","forward":false}"#), None);
    }
}
