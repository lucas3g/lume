// Modelos do Claude, como o Claude Code instalado os informa: um lançamento aparece sem versão nova do Lume.

import { api } from "../api";
import { MODELS, MORE_MODELS } from "../types";

type Model = { id: string; label: string };

export const models = $state<{ main: Model[]; more: Model[] }>({ main: [...MODELS], more: [...MORE_MODELS] });

/** O Claude Code se atualiza com o Lume aberto: a lista é pedida de novo depois deste tempo. */
const REFRESH_MS = 60 * 60 * 1000;
let loadedAt = 0;

/** Pede a lista ao Claude Code, no máximo uma vez por hora; se falhar, fica a que já estava. */
export async function loadModels(): Promise<void> {
  if (Date.now() - loadedAt < REFRESH_MS) return;
  loadedAt = Date.now();
  try {
    const listed = await api.cliModels("claude");
    const more = listed.filter((m) => m.older);
    // Sem conta conectada vêm só os apelidos, sem as versões: a reserva informa mais.
    if (!more.length) throw new Error("lista incompleta");
    models.main = listed.filter((m) => !m.older);
    models.more = more;
  } catch {
    loadedAt = 0;
  }
}

export function modelLabel(id: string): string {
  return [...models.main, ...models.more, ...MORE_MODELS].find((m) => m.id === id)?.label ?? id;
}

/** Todos os modelos para um seletor; o salvo entra mesmo que o Claude Code não o liste mais. */
export function modelOptions(saved?: string): Model[] {
  const all = [...models.main, ...models.more];
  return saved && !all.some((m) => m.id === saved) ? [...all, { id: saved, label: modelLabel(saved) }] : all;
}
