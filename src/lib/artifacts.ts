// Artifacts: blocos de código visuais (HTML ou SVG) que ganham prévia ao lado da conversa.

import { marked, type Token } from "marked";
import { memo } from "./memo";

export interface Artifact {
  kind: "html" | "svg";
  title: string;
  code: string;
}

const KIND_BY_LANG: Record<string, Artifact["kind"]> = { html: "html", svg: "svg" };
const DEFAULT_TITLE: Record<Artifact["kind"], string> = { html: "Página", svg: "Imagem" };

function titleOf(kind: Artifact["kind"], code: string): string {
  const match = code.match(/<title[^>]*>([^<]+)<\/title>/i) ?? code.match(/<h1[^>]*>([^<]+)<\/h1>/i);
  return match?.[1].trim() || DEFAULT_TITLE[kind];
}

/** Blocos ```html e ```svg completos de uma resposta. */
export const extractArtifacts = memo((text: string): Artifact[] => {
  if (!/(```|~~~)\s*(html|svg)/i.test(text)) return [];
  const found: Artifact[] = [];
  const visit = (tokens: Token[]) => {
    for (const token of tokens) {
      if (token.type === "code") {
        const kind = KIND_BY_LANG[(token.lang ?? "").trim().toLowerCase()];
        if (kind && token.text.trim()) found.push({ kind, code: token.text, title: titleOf(kind, token.text) });
      } else if ("tokens" in token && token.tokens) {
        visit(token.tokens);
      }
    }
  };
  visit(marked.lexer(text));
  return found;
}, 2000);

/** Versões de um artifact: os de mesmo tipo e título, na ordem em que apareceram na conversa. */
export function versionsOf(artifact: Artifact, all: Artifact[]): Artifact[] {
  const same = all.filter((a) => a.kind === artifact.kind && a.title === artifact.title);
  return same.length ? same : [artifact];
}

export function fileNameFor(artifact: Artifact): string {
  const base = artifact.title.toLowerCase().normalize("NFD").replace(/[^a-z0-9]+/g, "-").replace(/^-|-$/g, "");
  return `${base || "artifact"}.${artifact.kind}`;
}

/** Tipo da mensagem com que a prévia pede para abrir um link. */
export const PREVIEW_LINK = "lume:open-link";

// A prévia é isolada e não alcança o app: o clique num link vira um pedido ao painel, que abre no navegador.
// Na captura, para valer mesmo se a página parar a propagação do clique; o pedido espera o fim do clique
// para respeitar a página que o cancelou (`preventDefault`).
const LINK_SCRIPT = `<script>
for (const type of ["click", "auxclick"]) addEventListener(type, (e) => {
  const a = e.button < 2 && e.target.closest?.("a, area");
  const href = a && (a.getAttribute("href") ?? a.getAttribute("xlink:href"))?.trim();
  if (!a || href == null || /^(#|javascript:)/i.test(href)) return;
  let canceled = e.defaultPrevented;
  e.preventDefault();
  e.preventDefault = () => { canceled = true; };
  setTimeout(() => {
    if (!canceled && URL.canParse(href, document.baseURI)) parent.postMessage({ type: "${PREVIEW_LINK}", url: new URL(href, document.baseURI).href }, "*");
  });
}, true);
// O "Abrir link" do menu do sistema carregaria a página dentro da prévia.
addEventListener("contextmenu", (e) => { if (e.target.closest?.("a, area")) e.preventDefault(); }, true);
<\/script>`;

/** Documento exibido na prévia isolada. */
export function previewDocument(artifact: Artifact): string {
  if (artifact.kind === "html") return artifact.code + LINK_SCRIPT;
  return `<!doctype html><meta charset="utf-8"><body style="margin:0;display:grid;place-items:center;min-height:100vh;background:#fff">${artifact.code}${LINK_SCRIPT}</body>`;
}
