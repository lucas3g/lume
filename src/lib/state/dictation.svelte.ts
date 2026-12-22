// Ditado no campo de mensagem: o que é falado entra no texto, na posição do cursor.

import { api, errorMessage } from "../api";
import type { DictationEvent } from "../types";

export const dictation = $state({
  available: false,
  /** `finishing`: o microfone já fechou e falta chegar o fim da transcrição. */
  status: "off" as "off" | "starting" | "listening" | "finishing",
  error: null as string | null,
});

/** Campo que recebe o texto. */
interface Field {
  read: () => string;
  write: (text: string) => void;
}

let run = 0;
let finished: Promise<boolean> = Promise.resolve(true);
let settle = (_complete: boolean) => {};

/** Ligar e desligar chegam ao núcleo na ordem em que foram pedidos: fora dela, o microfone ficaria aberto. */
let calls: Promise<void> = Promise.resolve();
function inOrder(call: () => Promise<void>): Promise<void> {
  const next = calls.then(call);
  calls = next.catch(() => {});
  return next;
}

export async function detectDictation(): Promise<void> {
  dictation.available = await api.dictationAvailable();
}

function close(complete: boolean): void {
  run++;
  dictation.status = "off";
  settle(complete);
}

/** Junta o trecho falado ao que vem antes, com um espaço só quando falta. */
function join(before: string, spoken: string): string {
  const text = spoken.trimStart();
  return !text || !before || /\s$/.test(before) ? before + text : `${before} ${text}`;
}

export function startDictation(field: Field, cursor: { start: number; end: number }): void {
  if (dictation.status !== "off") return;
  const id = ++run;
  dictation.status = "starting";
  dictation.error = null;
  finished = new Promise((resolve) => (settle = resolve));

  let shown = field.read();
  let before = shown.slice(0, cursor.start);
  let after = shown.slice(cursor.end);
  /** O fim do texto falado ainda é provisório: o próximo evento o substitui. */
  let partial = false;

  const onEvent = (event: DictationEvent) => {
    if (id !== run) return;
    if (event.kind === "listening") {
      if (dictation.status !== "finishing") dictation.status = "listening";
    } else if (event.kind === "text") {
      // Outra parte da tela mudou o texto (ex.: uma sugestão): o ditado segue depois dele. Se ela só
      // acrescentou algo a um trecho provisório, o trecho continua no lugar, para não sair repetido.
      const now = field.read();
      if (now !== shown) {
        if (partial && now.startsWith(shown)) after += now.slice(shown.length);
        else [before, after] = [now, ""];
      }
      partial = !event.done;
      const spoken = join(before, event.text);
      shown = after && !/^\s/.test(after) && !/\s$/.test(spoken) ? `${spoken} ${after}` : spoken + after;
      if (event.done) before = spoken;
      field.write(shown);
    } else {
      if (event.kind === "error") dictation.error = event.message;
      close(event.kind === "ended");
    }
  };
  inOrder(() => api.dictationStart(onEvent)).catch((e) => onEvent({ kind: "error", message: errorMessage(e) }));
}

/** Fecha o microfone e espera o fim da transcrição entrar no campo; `false` se ela falhou ou foi descartada. */
export function finishDictation(): Promise<boolean> {
  if (dictation.status === "starting") {
    // O microfone ainda não abriu: não há o que esperar.
    cancelDictation();
    return Promise.resolve(true);
  }
  if (dictation.status === "listening") {
    dictation.status = "finishing";
    void inOrder(() => api.dictationStop(false));
  }
  return finished;
}

/** Fecha o microfone sem esperar mais texto (ex.: o usuário trocou de conversa). */
export function cancelDictation(): void {
  dictation.error = null;
  if (dictation.status === "off") return;
  close(false);
  void inOrder(() => api.dictationStop(true));
}
