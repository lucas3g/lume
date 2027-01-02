// Estado das conversas: lista, mensagens da conversa aberta e respostas em andamento.

import { openUrl } from "@tauri-apps/plugin-opener";
import { api, errorMessage } from "../api";
import { DEFAULT_MODEL, type ChatEvent, type Conversation, type Message, type PastedImage, type TeamMember } from "../types";
import { loadProjects } from "./projects.svelte";
import { parseInput, parseToolUse, summarize, type RunningTool } from "../tools";
import { designUrl } from "../pipeline";
import { forgetMemos } from "../memo";
import { chimeWaiting } from "../sound";
import { markSeen, markUnseen } from "./marks.svelte";
import { isStageConversation } from "./pipelines.svelte";
import { applySubagentStep, forgetSubagents, loadSubagents, settleSubagents } from "./subagents.svelte";

/** Resposta em andamento de uma conversa. */
export interface Turn {
  text: string;
  status: string | null;
  account: string | null;
  context: string[];
  /** A resposta terminou; só subagentes em segundo plano seguem trabalhando, e dá para conversar. */
  waiting: boolean;
  /** Ferramentas rodando agora, antes de virarem mensagens gravadas. */
  running: RunningTool[];
  /** Comandos que seguem rodando em segundo plano depois de a chamada deles voltar. */
  background: RunningTool[];
  /** Quando começou a sequência de ferramentas em curso (ms); texto do agente encerra a sequência. */
  toolsSince: number | null;
  /** Bot do time do chat que está trabalhando. */
  member: TeamMember | null;
}

/** Como terminou o último turno, quando não foi com uma resposta. */
export type Outcome =
  | { kind: "error"; message: string }
  /** `resumes`: o Lume continua sozinho quando uma conta voltar. */
  | { kind: "exhausted"; resetsAt: number | null; resumes: boolean }
  | null;

/** Mensagem mandada enquanto o agente trabalha: espera o fim do turno, ou vai já com "Enviar agora". */
export interface QueuedMessage {
  id: string;
  text: string;
  attachments: string[];
  images: (PastedImage & { preview?: string })[];
  /** Entregue ao agente, esperando ele ler. */
  sending: boolean;
  /** O agente desta conta não lê mensagens no meio do turno. */
  waitsForEnd: boolean;
  /** Esperando a resposta rápida, que responde sem interromper o turno. */
  asking?: boolean;
}

/** Pedido de autorização do agente aguardando resposta. */
export interface PermissionRequest {
  requestId: string;
  tool: string;
  input: string;
}

/** O que acompanha a resposta a um pedido, além de permitir ou negar. */
export interface DecisionExtras {
  answers?: [string, string][];
  nextMode?: string;
  feedback?: string;
}

export const chat = $state({
  conversations: [] as Conversation[],
  activeId: null as string | null,
  messages: [] as Message[],
  turns: {} as Record<string, Turn>,
  outcomes: {} as Record<string, Outcome>,
  /** Pedido de autorização mostrado agora em cada conversa. */
  permissions: {} as Record<string, PermissionRequest>,
  /** Pedidos que chegaram enquanto outro esperava (ex.: um subagente lendo dois arquivos ao mesmo tempo):
   *  aparecem um depois do outro, para nenhum ficar sem resposta. */
  permissionQueue: {} as Record<string, PermissionRequest[]>,
  /** Mensagens na fila de cada conversa, na ordem em que foram escritas. */
  queued: {} as Record<string, QueuedMessage[]>,
  /** Mensagem do usuário sendo editada: o envio ramifica a conversa antes dela. */
  editing: null as { messageId: number; original: string } | null,
});

let localId = -1;

function localMessage(role: Message["role"], content: string): Message {
  return { id: localId--, role, content, account_id: null, meta: null, created_at: Math.floor(Date.now() / 1000) };
}

export function activeConversation(): Conversation | undefined {
  return chat.conversations.find((c) => c.id === chat.activeId);
}

export async function loadConversations(): Promise<void> {
  chat.conversations = await api.listConversations();
}

/** Ao abrir o app: as conversas que pararam no limite de todas as contas e esperam uma voltar. */
export async function loadParked(): Promise<void> {
  for (const [id, resetsAt] of Object.entries(await api.listParked())) {
    chat.outcomes[id] ??= { kind: "exhausted", resetsAt, resumes: true };
  }
}

/** Ao abrir (ou recarregar) a tela: as perguntas e autorizações que já esperavam você nos turnos em andamento. */
export async function loadOpenRequests(): Promise<void> {
  for (const event of await api.listOpenRequests()) handleChatEvent(event);
}

/** A conversa parada no limite não continua mais sozinha. */
export async function forgetParked(id: string): Promise<void> {
  await api.forgetParked(id);
  const outcome = chat.outcomes[id];
  if (outcome?.kind === "exhausted") chat.outcomes[id] = { ...outcome, resumes: false };
}

export async function openConversation(id: string | null): Promise<void> {
  if (id !== chat.activeId) forgetMemos();
  chat.activeId = id;
  chat.editing = null;
  if (!id) {
    chat.messages = [];
    return;
  }
  const [messages] = await Promise.all([api.listMessages(id), loadSubagents(id)]);
  chat.messages = messages;
  // Sem turno em andamento, nenhum subagente gravado pode estar trabalhando.
  if (!chat.turns[id]) settleSubagents(id);
}

export async function removeConversation(id: string): Promise<void> {
  await api.deleteConversation(id);
  delete chat.turns[id];
  delete chat.outcomes[id];
  delete chat.permissions[id];
  delete chat.permissionQueue[id];
  delete chat.queued[id];
  forgetSubagents(id);
  markSeen(id);
  if (chat.activeId === id) await openConversation(null);
  await loadConversations();
}

export async function setAgent(agentId: string | null): Promise<void> {
  const conversation = activeConversation();
  if (!conversation) return;
  conversation.agent_id = agentId;
  await api.setConversationAgent(conversation.id, agentId);
}

export async function setEffort(effort: string): Promise<void> {
  const conversation = activeConversation();
  if (!conversation) return;
  conversation.effort = effort;
  await api.setConversationEffort(conversation.id, effort);
}

// Trocas de modo vão ao backend uma de cada vez: com Shift+Tab rápido, a última escolha é a que fica.
let modeQueue: Promise<unknown> = Promise.resolve();

export async function setMode(mode: string): Promise<void> {
  const conversation = activeConversation();
  if (!conversation) return;
  const previous = conversation.permission_mode;
  conversation.permission_mode = mode;
  const saving = modeQueue.then(() => api.setConversationMode(conversation.id, mode));
  modeQueue = saving.catch(() => {});
  try {
    await saving;
  } catch (error) {
    // Falhou: a tela volta ao modo anterior, a menos que outra troca já tenha vindo depois.
    if (conversation.permission_mode === mode) conversation.permission_mode = previous;
    throw error;
  }
}

export async function setModel(model: string): Promise<void> {
  const conversation = activeConversation();
  if (!conversation) return;
  conversation.model = model;
  await api.setConversationModel(conversation.id, model);
}

/** Envia a mensagem, criando a conversa se ainda não houver uma aberta. */
/** O que acompanha uma mensagem além do texto. */
export interface SendOptions {
  model?: string;
  /** Agente e projeto de uma conversa nova. */
  agentId?: string | null;
  projectId?: string | null;
  /** Esforço escolhido antes de a conversa existir. */
  effort?: string;
  /** Caminhos dos arquivos anexados. */
  attachments?: string[];
  /** Imagens coladas no campo de mensagem. */
  images?: PastedImage[];
}

function fileName(path: string): string {
  return path.split(/[\\/]/).pop() ?? path;
}

/** Nova conversa com as mensagens anteriores a `beforeMessage`, já aberta. */
export async function branchAt(beforeMessage: number): Promise<string | null> {
  const id = chat.activeId;
  if (!id) return null;
  const branch = await api.branchConversation(id, beforeMessage);
  chat.conversations.unshift(branch);
  chat.activeId = branch.id;
  chat.messages = await api.listMessages(branch.id);
  return branch.id;
}

/** Repete a pergunta que gerou a resposta, em um ramo novo da conversa. */
export async function regenerate(assistantMessage: Message): Promise<void> {
  const asked = [...chat.messages].reverse().find((m) => m.role === "user" && m.id < assistantMessage.id);
  if (!asked || !(await branchAt(asked.id))) return;
  await send(asked.content, resendOptions(asked));
}

/** Anexos guardados com a mensagem, para reenviá-la igual. */
function resendOptions(message: Message): SendOptions {
  if (!message.meta) return {};
  try {
    const meta = JSON.parse(message.meta) as { paths?: string[]; images?: PastedImage[] };
    return { attachments: meta.paths ?? [], images: meta.images ?? [] };
  } catch {
    return {};
  }
}

export function startEdit(message: Message): void {
  chat.editing = { messageId: message.id, original: message.content };
}

export function cancelEdit(): void {
  chat.editing = null;
}

/** Envia a mensagem; `false` quando o envio falhou (o motivo fica em `chat.outcomes`). */
export async function send(text: string, options: SendOptions = {}): Promise<boolean> {
  const { model = DEFAULT_MODEL, agentId = null, projectId = null, effort, attachments = [], images = [] } = options;
  if (chat.editing) {
    const { messageId } = chat.editing;
    chat.editing = null;
    await branchAt(messageId);
  }
  let id = chat.activeId;
  if (!id) {
    const created = await api.createConversation(model);
    if (agentId) {
      await api.setConversationAgent(created.id, agentId);
      created.agent_id = agentId;
    }
    if (projectId) {
      await api.setConversationProject(created.id, projectId);
      created.project_id = projectId;
    }
    if (effort && effort !== created.effort) {
      await api.setConversationEffort(created.id, effort);
      created.effort = effort;
    }
    chat.conversations.unshift(created);
    chat.activeId = id = created.id;
    chat.messages = [];
  }
  return deliver(id, text, attachments, images);
}

/** Inicia o turno de uma conversa que já existe (aberta ou não). */
async function deliver(id: string, text: string, attachments: string[], images: PastedImage[]): Promise<boolean> {
  chat.outcomes[id] = null;
  chat.turns[id] = { text: "", status: null, account: null, context: [], waiting: false, running: [], background: [], toolsSince: null, member: null };
  let sentId: number | null = null;
  if (chat.activeId === id) {
    const sent = localMessage("user", text || "Veja as imagens anexadas.");
    const names = [...attachments.map(fileName), ...images.map((i) => i.name)];
    if (names.length) sent.meta = JSON.stringify({ attachments: names, images });
    chat.messages.push(sent);
    sentId = sent.id;
  }
  try {
    await api.sendMessage(id, text, attachments, images);
    return true;
  } catch (e) {
    delete chat.turns[id];
    chat.outcomes[id] = { kind: "error", message: errorMessage(e) };
    // A mensagem não foi enviada: sai da conversa (o texto volta para o campo).
    if (sentId !== null) chat.messages = chat.messages.filter((m) => m.id !== sentId);
    return false;
  }
}

const imagesOnly = (images: QueuedMessage["images"]): PastedImage[] =>
  images.map(({ name, media_type, data }) => ({ name, media_type, data }));

/** Põe a mensagem na fila da conversa enquanto o agente trabalha. */
export function enqueue(id: string, text: string, attachments: string[], images: QueuedMessage["images"]): string {
  const item: QueuedMessage = { id: crypto.randomUUID(), text, attachments, images, sending: false, waitsForEnd: false };
  chat.queued[id] = [...(chat.queued[id] ?? []), item];
  return item.id;
}

export function unqueue(id: string, messageId: string): void {
  chat.queued[id] = (chat.queued[id] ?? []).filter((m) => m.id !== messageId || m.sending);
}

/** Entrega já a mensagem da fila: o agente a lê no próximo passo, sem parar o que está fazendo. */
export async function sendNow(id: string, messageId: string): Promise<void> {
  const item = chat.queued[id]?.find((m) => m.id === messageId);
  if (!item || item.sending) return;
  if (!chat.turns[id]) {
    unqueue(id, messageId);
    await deliver(id, item.text, item.attachments, imagesOnly(item.images));
    return;
  }
  item.sending = true;
  let accepted = false;
  try {
    accepted = await api.injectMessage(id, item.id, item.text, item.attachments, imagesOnly(item.images));
  } catch {
    accepted = false;
  }
  if (!accepted) {
    item.sending = false;
    item.waitsForEnd = true;
  }
}

/** O que o agente está fazendo agora, como a tela mostra, para a resposta rápida. */
function progressOf(turn: Turn): string {
  const now = Date.now();
  const tool = (t: RunningTool, note: string) => {
    const { label, target } = summarize(t.name, t.input);
    return `- ${[label, target].filter(Boolean).join(": ")} (${note}${Math.round((now - t.startedAt) / 1000)}s)`;
  };
  const lines = [
    ...(turn.status ? [`Situação: ${turn.status}`] : []),
    ...turn.running.map((t) => tool(t, "rodando há ")),
    ...turn.background.map((t) => tool(t, "em segundo plano há ")),
  ];
  const text = turn.text.trim();
  if (text) lines.push(`Texto que está escrevendo: ${text.length > 800 ? `…${text.slice(-800)}` : text}`);
  return lines.join("\n");
}

/** Responde na hora à mensagem mandada com o agente trabalhando, sem interromper o turno. Pedidos para
 *  a tarefa também vão ao agente. Se a resposta rápida falhar, a mensagem segue o caminho de sempre. */
export async function askAside(id: string, text: string): Promise<void> {
  const turn = chat.turns[id];
  const messageId = enqueue(id, text, [], []);
  const item = chat.queued[id]?.find((m) => m.id === messageId);
  if (!turn || !item) return sendNow(id, messageId);
  item.asking = true;
  let result: { forward: boolean; delivered: boolean } | null = null;
  try {
    result = await api.quickReply(id, messageId, text, progressOf(turn));
  } catch {
    result = null;
  }
  const current = chat.queued[id]?.find((m) => m.id === messageId);
  if (current) current.asking = false;
  if (!result) return sendNow(id, messageId);
  // A resposta já está gravada. Pedido que o agente não recebeu (o turno acabou, ou o serviço não lê no
  // meio do turno) fica na fila e vai depois, como uma mensagem normal (só então é gravado).
  if (!result.forward || result.delivered) unqueue(id, messageId);
  else if (current) current.waitsForEnd = true;
  // Recarrega sem limpar o texto que o agente está escrevendo.
  if (chat.activeId === id) {
    const messages = await api.listMessages(id);
    if (chat.activeId === id) chat.messages = messages;
  }
  // O turno acabou enquanto esta esperava, e `finish` não pulou a vez dela: puxa a fila agora, na ordem.
  // Como em `finish`, turno que acabou em erro ou no limite das contas não puxa a fila.
  const next = chat.queued[id]?.[0];
  if (!chat.turns[id] && !chat.outcomes[id] && next && !next.asking) await sendNow(id, next.id);
}

/** Abre uma sessão de agente na pasta; a pasta vira (ou reutiliza) um projeto. */
export async function startAgentSession(folder: string, model = DEFAULT_MODEL): Promise<void> {
  const created = await api.startFolderSession(folder, model);
  // Sessões antigas da mesma pasta podem ter sido adotadas pelo projeto.
  await Promise.all([loadConversations(), loadProjects()]);
  chat.activeId = created.id;
  chat.messages = [];
}

/** Sessão em uma cópia isolada (worktree) do projeto. */
export async function startIsolatedSession(projectId: string, model = DEFAULT_MODEL): Promise<void> {
  const created = await api.startIsolatedSession(projectId, model);
  await loadConversations();
  chat.activeId = created.id;
  chat.messages = [];
}

/** Tira o pedido da tela e mostra o próximo da fila, se houver. */
function showNextPermission(id: string): void {
  const next = chat.permissionQueue[id]?.shift();
  if (next) chat.permissions[id] = next;
  else delete chat.permissions[id];
  if (!chat.permissionQueue[id]?.length) delete chat.permissionQueue[id];
}

/** Responde ao pedido de autorização da conversa aberta. */
export function decide(allow: boolean, always: boolean, extras: DecisionExtras = {}): Promise<void> {
  return chat.activeId ? decideFor(chat.activeId, allow, always, extras) : Promise.resolve();
}

/** Responde ao pedido de autorização de uma conversa qualquer (ex.: a de uma etapa da esteira, sem abri-la no chat). */
export async function decideFor(id: string, allow: boolean, always: boolean, extras: DecisionExtras = {}): Promise<void> {
  const request = chat.permissions[id];
  if (!request) return;
  showNextPermission(id);
  const turn = chat.turns[id];
  const status = turn?.status ?? null;
  // Com outro pedido na fila, o turno segue esperando você.
  if (turn && !chat.permissions[id]) turn.status = null;
  const conversation = chat.conversations.find((c) => c.id === id);
  const mode = conversation?.permission_mode;
  if (allow && extras.nextMode && conversation) conversation.permission_mode = extras.nextMode;
  try {
    await api.decidePermission({ conversationId: id, requestId: request.requestId, tool: request.tool, allow, always, ...extras });
  } catch (e) {
    // A resposta não chegou: o agente continua esperando, então o pedido volta para a tela (na frente da fila).
    if (chat.turns[id]) {
      const shown = chat.permissions[id];
      if (shown) chat.permissionQueue[id] = [shown, ...(chat.permissionQueue[id] ?? [])];
      chat.permissions[id] = request;
      chat.turns[id].status = status;
      if (conversation && mode !== undefined) conversation.permission_mode = mode;
    }
    throw e;
  }
  // "Permitir sempre": os pedidos da mesma ferramenta que já esperavam na fila saem liberados também.
  if (allow && always) {
    while (chat.permissions[id]?.tool === request.tool) await decideFor(id, true, false);
    const same = (chat.permissionQueue[id] ?? []).filter((p) => p.tool === request.tool);
    // Cada um sai da fila só depois de liberado: se a resposta falhar, os que restam seguem esperando você.
    for (const p of same) {
      await api.decidePermission({ conversationId: id, requestId: p.requestId, tool: p.tool, allow: true, always: false });
      chat.permissionQueue[id] = (chat.permissionQueue[id] ?? []).filter((q) => q.requestId !== p.requestId);
      if (!chat.permissionQueue[id].length) delete chat.permissionQueue[id];
    }
  }
}

/** Manda para segundo plano um comando em execução: ele segue rodando e o agente continua. */
export function backgroundTool(toolId: string): void {
  const id = chat.activeId;
  const tool = id ? chat.turns[id]?.running.find((r) => r.id === toolId) : undefined;
  if (!id || !tool || tool.backgrounded) return;
  // Já esconde o botão e mostra o aviso (antes de o fim do comando poder chegar); volta se o
  // pedido não chegou à CLI (ex.: o comando acabou antes).
  const turn = chat.turns[id];
  tool.backgrounded = true;
  turn.background.push({ ...tool });
  const undo = () => {
    tool.backgrounded = false;
    turn.background = turn.background.filter((b) => b.id !== toolId);
  };
  void api.backgroundTool(id, toolId).then((sent) => sent || undo(), undo);
}

/** Abre o artifact do Claude Design no navegador; se não der, avisa na conversa. */
export function openDesign(url: string): void {
  const id = chat.activeId;
  openUrl(url).catch((e) => {
    if (chat.activeId === id) chat.messages.push(localMessage("notice", errorMessage(e)));
  });
}

export function cancel(): void {
  if (chat.activeId) void api.cancelMessage(chat.activeId);
}

/** Encerra o turno. Depois de uma resposta completa, a próxima mensagem da fila é enviada. */
async function finish(id: string, outcome: Outcome = null, continueQueue = true): Promise<void> {
  delete chat.turns[id];
  delete chat.permissions[id];
  delete chat.permissionQueue[id];
  chat.outcomes[id] = outcome;
  settleSubagents(id);
  // Entregues e não lidas (o turno acabou antes): voltam a esperar a vez.
  for (const item of chat.queued[id] ?? []) item.sending = false;
  if (chat.activeId === id) {
    chat.messages = await api.listMessages(id);
    // A resposta trouxe um artifact do Claude Design: abre no navegador.
    const last = chat.messages.at(-1);
    // Só com a linha `DESIGN:`: um link de artifact apenas citado na resposta não abre nada.
    // Só ao fim de uma resposta completa (parar não reabre o design anterior); a etapa do Designer
    // da esteira não abre o design sozinha.
    const done = continueQueue && !outcome && !isStageConversation(id);
    const tagged = done && last?.role === "assistant" ? last.content.split("\n").reverse().find((l) => /^\W*DESIGN:/i.test(l.trim())) : undefined;
    const url = tagged ? designUrl(tagged) : null;
    if (url) openDesign(url);
  }
  await loadConversations();
  // A primeira da fila esperando a resposta rápida segura a fila: ao terminar, ela puxa a próxima.
  const first = chat.queued[id]?.[0];
  const next = continueQueue && !outcome && !chat.turns[id] && !first?.asking ? first : undefined;
  if (next) {
    chat.queued[id] = chat.queued[id].slice(1);
    // Se ela não saiu, nenhum turno novo começou: a conversa terminou aqui.
    if (await deliver(id, next.text, next.attachments, imagesOnly(next.images))) return;
  }
  // Terminou (o que você parou não conta, nem o turno que o Lume ainda vai continuar): fica marcada até
  // ser vista. Com ela na tela, a marca sai na hora (ver `+page.svelte`).
  const resumes = outcome?.kind === "exhausted" && outcome.resumes;
  if (continueQueue && !resumes && !chat.turns[id] && chat.conversations.some((c) => c.id === id)) markUnseen(id);
}

const TOOL_LABELS: Record<string, string> = {
  WebSearch: "Buscando na web",
  WebFetch: "Lendo uma página",
  Skill: "Carregando uma skill",
  Artifact: "Criando no Claude Design",
};

/** Eventos que indicam um turno em andamento, mesmo que iniciado por outra janela. */
const TURN_ACTIVITY = new Set<ChatEvent["kind"]>(["resumed", "account", "context", "delta", "thinking", "subagent", "agent_step", "tool", "tool_start", "tool_task", "step", "permission", "waiting", "member"]);

/** Eventos do agente principal: um deles depois da espera significa que ele voltou a trabalhar. */
const MAIN_ACTIVITY = new Set<ChatEvent["kind"]>(["delta", "thinking", "tool", "tool_start", "permission", "injected"]);

const SUBAGENT_PREFIX = "Subagente: ";
const SUBAGENT_MAX = 90;

/** Última linha do que o subagente escreveu, encurtada, como situação do turno. */
function subagentStatus(current: string | null, delta: string): string {
  const previous = current?.startsWith(SUBAGENT_PREFIX) ? current.slice(SUBAGENT_PREFIX.length) : "";
  const text = (previous + delta).split("\n").filter((l) => l.trim()).pop() ?? "";
  return SUBAGENT_PREFIX + (text.length > SUBAGENT_MAX ? "…" + text.slice(-SUBAGENT_MAX) : text);
}

/** Quanto do texto em andamento de cada conversa já foi gravado e só espera a lista de mensagens chegar. */
const recordedText = new Map<string, { turn: Turn; length: number }>();

/**
 * O texto em andamento foi gravado: some do turno e passa a vir da lista de mensagens. Ele (e o que
 * `then` tirar da tela) só sai quando a lista chega: sair antes encolhia a conversa por um instante e
 * a rolagem subia.
 */
function takeRecorded(id: string, then?: () => void): void {
  const turn = chat.turns[id];
  // Fora da conversa aberta, só busca para tirar das que rodam as ferramentas já gravadas.
  if (chat.activeId !== id && !turn?.running.length) {
    if (turn) turn.text = "";
    recordedText.delete(id);
    then?.();
    return;
  }
  if (turn) recordedText.set(id, { turn, length: turn.text.length });
  const settle = () => {
    // O texto que chegou depois do pedido continua na tela; um turno que já acabou (ou outro) não é cortado.
    const cut = recordedText.get(id);
    recordedText.delete(id);
    if (cut && chat.turns[id] === cut.turn) cut.turn.text = cut.turn.text.slice(cut.length);
    then?.();
  };
  void api.listMessages(id).then((messages) => {
    // A resposta de uma conversa que o usuário já deixou não substitui a aberta.
    if (chat.activeId === id) chat.messages = messages;
    settle();
    const live = chat.turns[id];
    if (live?.running.length) {
      const recorded = new Set(messages.filter((m) => m.role === "tool").map((m) => parseToolUse(m.content)?.id));
      live.running = live.running.filter((r) => !recorded.has(r.id));
    }
  }, settle);
}

/** Aplica ao estado um evento vindo do núcleo. */
export function handleChatEvent(event: ChatEvent): void {
  const id = event.conversation_id;
  if (!chat.turns[id] && TURN_ACTIVITY.has(event.kind)) {
    chat.turns[id] = { text: "", status: null, account: null, context: [], waiting: false, running: [], background: [], toolsSince: null, member: null };
  }
  const turn = chat.turns[id];
  if (turn?.waiting && MAIN_ACTIVITY.has(event.kind)) turn.waiting = false;
  switch (event.kind) {
    case "title": {
      const conversation = chat.conversations.find((c) => c.id === id);
      if (conversation) conversation.title = event.title;
      break;
    }
    case "account":
      if (turn) turn.account = event.name;
      break;
    case "context":
      if (turn) turn.context = event.titles;
      break;
    case "delta":
      if (turn) {
        turn.text += event.text;
        turn.status = null;
        if (!turn.running.length) turn.toolsSince = null;
      }
      break;
    case "thinking":
      if (turn && !turn.text) turn.status = "Pensando";
      break;
    case "subagent":
      if (turn) turn.status = subagentStatus(turn.status, event.text);
      break;
    case "waiting":
      // A resposta foi gravada; só os agentes em segundo plano seguem trabalhando.
      if (turn) {
        turn.waiting = true;
        turn.status = null;
      }
      takeRecorded(id);
      break;
    case "agent_step":
      applySubagentStep(id, event.parent, event.step);
      break;
    case "tool":
      if (turn) turn.status = TOOL_LABELS[event.name] ?? (event.name.startsWith("mcp__") ? "Usando um conector" : `Usando ${event.name}`);
      break;
    case "tool_start":
      if (turn) {
        const now = Date.now();
        turn.toolsSince ??= now;
        turn.running.push({ id: event.id, name: event.name, input: parseInput(event.input), startedAt: now, task: false, backgrounded: false });
      }
      break;
    case "tool_task": {
      const tool = turn?.running.find((r) => r.id === event.id);
      if (!tool) break;
      tool.task = true;
      // Já começou em segundo plano: não há o que mandar para lá, e o comando ganha o aviso.
      if (event.background) {
        tool.backgrounded = true;
        if (!turn?.background.some((b) => b.id === event.id)) turn?.background.push({ ...tool });
      }
      break;
    }
    case "task_done":
      if (turn) turn.background = turn.background.filter((b) => b.id !== event.id);
      break;
    case "step":
      // Um trecho de texto ou uso de ferramenta foi gravado: passa a vir da lista de mensagens.
      takeRecorded(id);
      break;
    case "injected":
      // O agente leu a mensagem: ela sai da fila e passa a vir da lista de mensagens.
      takeRecorded(id, () => (chat.queued[id] = (chat.queued[id] ?? []).filter((m) => m.id !== event.id)));
      break;
    case "permission": {
      const request = { requestId: event.request_id, tool: event.tool, input: event.input };
      const known = chat.permissions[id]?.requestId === request.requestId || chat.permissionQueue[id]?.some((p) => p.requestId === request.requestId);
      // Veio pelo evento e também na lista de quando a tela carregou.
      if (known) break;
      chimeWaiting();
      // Já há um pedido na tela: este espera a vez, em vez de tomar o lugar dele.
      if (chat.permissions[id]) {
        chat.permissionQueue[id] = [...(chat.permissionQueue[id] ?? []), request];
      } else {
        chat.permissions[id] = request;
      }
      if (turn) turn.status = event.tool === "AskUserQuestion" ? "Aguardando sua resposta" : "Aguardando sua aprovação";
      break;
    }
    case "permission_cancelled":
      // O agente desistiu do pedido (ex.: a chamada foi interrompida): sai da tela ou da fila.
      if (chat.permissions[id]?.requestId === event.request_id) {
        showNextPermission(id);
        if (turn && !chat.permissions[id]) turn.status = null;
      } else if (chat.permissionQueue[id]) {
        chat.permissionQueue[id] = chat.permissionQueue[id].filter((p) => p.requestId !== event.request_id);
      }
      break;
    case "reset":
      // A tentativa foi descartada: as ferramentas dela não vão devolver resultado, e os pedidos de
      // autorização dela não valem mais (o processo que esperava a resposta acabou).
      delete chat.permissions[id];
      delete chat.permissionQueue[id];
      recordedText.delete(id);
      if (turn) {
        turn.text = "";
        turn.status = null;
        turn.running = [];
        turn.background = [];
        turn.toolsSince = null;
      }
      break;
    case "notice":
      if (chat.activeId === id) chat.messages.push(localMessage("notice", event.text));
      break;
    case "member":
      // Outro bot assumiu: a resposta do anterior e a marca da troca já estão gravadas.
      if (turn) {
        // O processo do anterior acabou: os pedidos de autorização que ele ainda fazia não valem mais (a tela
        // recarregada no meio do turno não sabe quem ele era).
        delete chat.permissions[id];
        delete chat.permissionQueue[id];
        // Aprovar o plano encerra o Planejador: a mensagem que ele não leu volta a esperar a vez.
        if (turn.member === "planner") {
          for (const item of chat.queued[id] ?? []) item.sending = false;
        }
        turn.member = event.member;
        turn.status = null;
        turn.running = [];
        turn.background = [];
        turn.toolsSince = null;
      }
      takeRecorded(id);
      break;
    case "done":
      void finish(id);
      break;
    case "cancelled":
      // Parar é decisão do usuário: a fila fica esperando.
      void finish(id, null, false);
      break;
    case "exhausted":
      void finish(id, { kind: "exhausted", resetsAt: event.resets_at, resumes: event.resumes });
      break;
    case "resumed":
      // Uma conta voltou e o núcleo retomou o turno parado no limite.
      chat.outcomes[id] = null;
      break;
    case "error":
      void finish(id, { kind: "error", message: event.message });
      break;
  }
}
