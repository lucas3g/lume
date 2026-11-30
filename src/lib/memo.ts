const caches: Map<string, unknown>[] = [];

/** Esquece tudo o que foi guardado: saídas de ferramentas e imagens coladas pesam, e só a conversa aberta precisa delas. */
export function forgetMemos(): void {
  for (const cache of caches) cache.clear();
}

/**
 * Guarda o resultado de uma função de texto. A cada passo do agente a conversa inteira é redesenhada;
 * sem isto, cada mensagem tem o Markdown (ou o JSON) refeito, e conversas longas travam a tela.
 * Ao lotar, sai o mais antigo.
 */
export function memo<T>(fn: (text: string) => T, limit: number): (text: string) => T {
  const cache = new Map<string, T>();
  caches.push(cache);
  return (text) => {
    if (cache.has(text)) return cache.get(text)!;
    const value = fn(text);
    if (cache.size >= limit) cache.delete(cache.keys().next().value!);
    cache.set(text, value);
    return value;
  };
}
