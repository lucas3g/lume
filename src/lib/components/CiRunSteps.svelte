<script lang="ts">
  import { api, errorMessage } from "../api";
  import { formatDuration } from "../format";
  import { liveClock } from "../state/clock.svelte";
  import type { CiRef } from "../tools";
  import type { CiRun, CiStep } from "../types";

  interface Props {
    conversationId: string;
    /** Execução do GitHub Actions que o comando acompanha. */
    target: CiRef;
  }
  let { conversationId, target }: Props = $props();

  const POLL_MS = 10_000;

  let run = $state<CiRun | null>(null);
  let error = $state<string | null>(null);

  // Primitivos: o alvo é recalculado a cada desenho, e só um id ou repositório novo recomeça a consulta.
  const runId = $derived(target.runId);
  const repo = $derived(target.repo);

  $effect(() => {
    const [conversation, id, repository] = [conversationId, runId, repo];
    let stopped = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    run = null;
    error = null;
    async function poll() {
      try {
        const next = await api.workspaceCiRun(conversation, id, repository);
        if (stopped) return;
        run = next;
        error = null;
      } catch (e) {
        if (stopped) return;
        error = errorMessage(e);
      }
      // Segue mesmo com a execução concluída: o comando ainda roda e pode reexecutá-la (`gh run rerun`).
      timer = setTimeout(poll, POLL_MS);
    }
    void poll();
    return () => {
      stopped = true;
      clearTimeout(timer);
    };
  });

  type Look = "ok" | "failed" | "cancelled" | "skipped" | "running" | "pending";
  const ICONS: Record<Look, string> = { ok: "✓", failed: "✕", cancelled: "⊘", skipped: "–", running: "", pending: "○" };
  const LABELS: Record<Look, string> = { ok: "Concluído", failed: "Falhou", cancelled: "Cancelado", skipped: "Pulado", running: "Em execução", pending: "Na fila" };

  function lookOf({ status, conclusion }: Pick<CiStep, "status" | "conclusion">): Look {
    if (status === "in_progress") return "running";
    if (status !== "completed") return "pending";
    if (conclusion === "success" || conclusion === "neutral") return "ok";
    return conclusion === "skipped" || conclusion === "cancelled" ? conclusion : "failed";
  }

  /** Quanto durou, ou há quanto tempo roda. */
  function timeOf(item: Pick<CiStep, "status" | "conclusion" | "started_at" | "completed_at">): string {
    const look = lookOf(item);
    if (look === "skipped") return "pulado";
    if (look === "pending") return "na fila";
    const start = Date.parse(item.started_at);
    const end = look === "running" ? liveClock.now : Date.parse(item.completed_at);
    // O gh escreve o ano 1 nas datas que ainda não existem.
    return start > 0 && end > 0 ? formatDuration(end - start) : "";
  }
</script>

{#snippet line(item: Pick<CiStep, "name" | "status" | "conclusion" | "started_at" | "completed_at">)}
  {@const look = lookOf(item)}
  <span class="icon {look}" role="img" aria-label={LABELS[look]} title={LABELS[look]}>
    {#if look === "running"}<span class="pulse"></span>{:else}{ICONS[look]}{/if}
  </span>
  <span class="name" title={item.name}>{item.name}</span>
  <span class="time">{timeOf(item)}</span>
{/snippet}

<div class="ci">
  {#if error}<p class="error-text">{error}</p>{/if}
  {#if run}
    {#each run.jobs as job (job.database_id)}
      {@const look = lookOf(job)}
      <!-- Abertos os que rodam ou falharam; os demais abrem com um clique. -->
      <details open={look === "running" || look === "failed"}>
        <summary>{@render line(job)}</summary>
        {#if job.steps?.length}
          <ol>
            {#each job.steps as step (step.number)}
              <li class:current={step.status === "in_progress"}>{@render line(step)}</li>
            {/each}
          </ol>
        {:else}
          <p class="muted">Nenhum passo começou ainda.</p>
        {/if}
      </details>
    {:else}
      <p class="muted">Nenhum job começou ainda.</p>
    {/each}
    <a href={run.url}>Abrir no GitHub ↗</a>
  {:else if !error}
    <p class="muted">Buscando os passos…</p>
  {/if}
</div>

<style>
  .ci { display: flex; flex-direction: column; gap: 6px; max-height: 420px; overflow-y: auto; padding: 10px 12px; border: 1px solid var(--border); border-radius: var(--radius); background: var(--surface); font-size: 12.5px; }
  summary, li { display: flex; align-items: center; gap: 8px; min-height: 26px; }
  summary { cursor: pointer; font-weight: 500; list-style: none; }
  summary::-webkit-details-marker { display: none; }
  ol { margin: 0; padding: 0 0 4px 22px; list-style: none; }
  li { color: var(--text-2); }
  li.current { color: var(--text); font-weight: 500; }
  .icon { flex-shrink: 0; width: 14px; display: inline-flex; justify-content: center; color: var(--muted); }
  .icon.ok { color: var(--ok); }
  .icon.failed { color: var(--danger-text); }
  .name { flex: 1; min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .time { flex-shrink: 0; font-size: 12px; font-weight: 400; font-variant-numeric: tabular-nums; color: var(--muted); }
  .pulse { width: 7px; height: 7px; border-radius: 50%; background: var(--accent-text); animation: pulse 1.2s ease-in-out infinite; }
  @keyframes pulse { 50% { opacity: 0.25; } }
  p { margin: 0; }
  .muted { color: var(--muted); }
  a { align-self: flex-start; font-size: 12px; }
</style>
