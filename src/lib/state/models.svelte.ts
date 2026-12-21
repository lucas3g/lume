// Modelos do Claude, como o Claude Code instalado os informa: um lançamento aparece sem versão nova do Lume.

import { api } from "../api";
import { MODELS, MORE_MODELS } from "../types";

type Model = { id: string; label: string };

export const models = $state<{ main: Model[]; more: Model[] }>({ main: [...MODELS], more: [...MORE_MODELS] });

/** Pede a lista ao Claude Code, ao abrir o Lume e a cada abertura do seletor (ele se atualiza com
 *  o Lume aberto, e a primeira resposta pode vir de um cache antigo); se falhar, fica a que já estava. */
export async function loadModels(): Promise<void> {
  try {
    const listed = await api.cliModels("claude");
    const more = listed.filter((m) => m.older);
    // Sem conta conectada vêm só os apelidos, sem as versões: a reserva informa mais.
    if (!more.length) return;
    models.main = listed.filter((m) => !m.older);
    models.more = more;
  } catch {
    // Fica a lista que já estava.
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
