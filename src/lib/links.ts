// Links: nada abre dentro do Lume, tudo vai para o navegador padrão do sistema.

import { openUrl } from "@tauri-apps/plugin-opener";

/** Abre no navegador padrão; ignora o que não for externo (ex.: rota do próprio app). */
export function openExternal(href: string): void {
  if (!URL.canParse(href)) return;
  const url = new URL(href);
  if (!["http:", "https:", "mailto:", "tel:"].includes(url.protocol) || url.origin === location.origin) return;
  openUrl(href).catch((e) => console.error("Não foi possível abrir o link", e));
}

/** O menu do sistema sobre um link tem "Abrir link", que troca a tela do Lume pela página: nos links ele não aparece. */
export function onLinkMenu(event: MouseEvent): void {
  if ((event.target as Element | null)?.closest?.("a, area")) event.preventDefault();
}

/** Clique em qualquer link da tela, inclusive com o botão do meio ou com Cmd/Ctrl. */
export function onLinkClick(event: MouseEvent): void {
  if (event.button > 1) return;
  const link = (event.target as Element | null)?.closest?.("a, area");
  const href = link?.getAttribute("href") ?? link?.getAttribute("xlink:href");
  if (href == null || href.startsWith("#")) return;
  // O app não tem links internos: um caminho relativo (ex.: `src/app.ts` numa resposta) tiraria o Lume da tela.
  event.preventDefault();
  if (URL.canParse(href, document.baseURI)) openExternal(new URL(href, document.baseURI).href);
}
