// Time do chat: os bots que atendem a primeira pergunta de cada conversa.

import type { TeamMember } from "./types";

export const TEAM: { id: TeamMember; label: string; role: string; optional: boolean }[] = [
  { id: "analyst", label: "Analista", role: "Lê o pedido primeiro e pergunta o que faltar", optional: true },
  { id: "planner", label: "Planejador", role: "No modo plano, escreve o plano para a sua aprovação", optional: false },
  { id: "implementer", label: "Implementador", role: "Nos outros modos, ou com o plano aprovado, faz o que foi pedido", optional: false },
  { id: "reviewer", label: "Revisor", role: "Confere a mudança sem ter participado dela; pode devolver", optional: true },
  { id: "qa", label: "QA", role: "Roda as verificações do projeto e escreve o roteiro manual; pode devolver", optional: true },
  { id: "code_review", label: "Code review", role: "Roda o /code-review na mudança, corrige e pergunta quando há dúvida", optional: true },
];

const CHECKERS: TeamMember[] = ["reviewer", "qa", "code_review"];
/** Trabalha numa sessão própria: não lê mensagens mandadas no meio do turno. */
export const isChecker = (member: TeamMember | null | undefined): boolean => !!member && CHECKERS.includes(member);

export const memberInfo = (id: unknown) => TEAM.find((m) => m.id === id);

/** O texto que chega, sem a linha de veredito, que é para o app (a gravada já vem sem ela). */
export const withoutVerdict = (text: string): string => text.replace(/(?:^|\n+)[*`_# ]*VEREDITO:?[^\n]*\s*$/i, "");
