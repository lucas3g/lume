<script lang="ts">
  import { onMount } from "svelte";
  import { api, errorMessage } from "../api";
  import Toggle from "../components/Toggle.svelte";
  import { loadModels, modelOptions } from "../state/models.svelte";
  import { TEAM } from "../team";
  import { EFFORTS, type TeamConfig, type TeamMember, type TeamMemberConfig } from "../types";

  let config = $state<TeamConfig | null>(null);
  let error = $state<string | null>(null);
  /** Bot com as instruções abertas, e o texto em edição. */
  let editing = $state<TeamMember | null>(null);
  let draft = $state("");

  onMount(() => {
    void loadModels();
    api.teamConfig().then((c) => (config = c), (e) => (error = errorMessage(e)));
  });

  /** Salvamentos em fila: um de cada vez, para a resposta de um não desfazer o seguinte. */
  let saving: Promise<unknown> = Promise.resolve();

  function save(change: (next: TeamConfig) => void): Promise<boolean> {
    const run = async () => {
      if (!config) return false;
      error = null;
      const previous = $state.snapshot(config);
      const next = $state.snapshot(config);
      change(next);
      config = next;
      try {
        config = await api.saveTeamConfig(next);
        return true;
      } catch (e) {
        config = previous;
        error = errorMessage(e);
        return false;
      }
    };
    const result = saving.then(run);
    saving = result;
    return result;
  }

  const set = (id: TeamMember, patch: Partial<TeamMemberConfig>) => save((c) => Object.assign(c.members[id], patch));

  function toggleInstructions(id: TeamMember) {
    if (editing === id) {
      editing = null;
      return;
    }
    draft = config?.members[id].instructions ?? "";
    editing = id;
  }

  async function saveInstructions(id: TeamMember) {
    if (await set(id, { instructions: draft })) editing = null;
  }

  /** Vazio, o Lume volta ao texto padrão do papel e o devolve. */
  async function restore(id: TeamMember) {
    if (await set(id, { instructions: "" })) draft = config?.members[id].instructions ?? "";
  }
</script>

<div class="page">
  <div class="page-inner">
    <header class="page-head">
      <div>
        <h1>Time do chat</h1>
        <p>A primeira pergunta de cada conversa passa por estes bots, na ordem. As mensagens seguintes vão direto para o agente.</p>
      </div>
      {#if config}
        <Toggle checked={config.enabled} label="Usar o time na primeira pergunta" onchange={(enabled) => void save((c) => (c.enabled = enabled))} />
      {/if}
    </header>

    {#if error}<p class="error-text" role="alert">{error}</p>{/if}

    {#if config}
      <section class="card team" class:off={!config.enabled} aria-label="Bots do time">
        {#each TEAM as bot, i (bot.id)}
          {@const member = config.members[bot.id]}
          <div class="bot">
            <div class="row">
              <span class="order" aria-hidden="true">{i + 1}</span>
              <div class="who" class:paused={!member.enabled}>
                <span class="name">{bot.label}</span>
                <span class="muted small">{bot.role}</span>
              </div>
              <label class="field">
                <span class="label">Modelo</span>
                <select class="input" aria-label={`Modelo do ${bot.label}`} value={member.model} onchange={(e) => void set(bot.id, { model: e.currentTarget.value })}>
                  <option value="">O da conversa</option>
                  {#each modelOptions(member.model) as m (m.id)}<option value={m.id}>{m.label}</option>{/each}
                </select>
              </label>
              <label class="field">
                <span class="label">Esforço</span>
                <select class="input" aria-label={`Esforço do ${bot.label}`} value={member.effort} onchange={(e) => void set(bot.id, { effort: e.currentTarget.value })}>
                  <option value="">O da conversa</option>
                  {#each EFFORTS as effort (effort.id)}<option value={effort.id}>{effort.label}</option>{/each}
                </select>
              </label>
              <button type="button" class="btn small" aria-expanded={editing === bot.id} onclick={() => toggleInstructions(bot.id)}>Instruções</button>
              {#if bot.optional}
                <Toggle checked={member.enabled} label={`Usar o ${bot.label}`} onchange={(enabled) => void set(bot.id, { enabled })} />
              {:else}
                <span class="muted small always">Sempre</span>
              {/if}
            </div>
            {#if editing === bot.id}
              <div class="edit">
                <textarea class="input" rows="9" aria-label={`Instruções do ${bot.label}`} bind:value={draft}></textarea>
                <div class="actions">
                  <button type="button" class="btn small" onclick={() => void restore(bot.id)}>Restaurar o padrão</button>
                  <span class="grow"></span>
                  <button type="button" class="btn small" onclick={() => (editing = null)}>Cancelar</button>
                  <button type="button" class="btn small primary" disabled={draft.trim() === member.instructions.trim()} onclick={() => void saveInstructions(bot.id)}>Salvar</button>
                </div>
              </div>
            {/if}
          </div>
        {/each}
      </section>
      <p class="muted small">
        O Revisor, o QA e o Code review só entram quando algum arquivo mudou. O modelo escolhido aqui vale nas contas do Claude; nas
        outras, vale o que a conversa usa. As mudanças valem a partir da próxima etapa. Tarefas agendadas e mensagens que começam
        com um comando (como /init) não passam pelo time.
      </p>
    {/if}
  </div>
</div>

<style>
  .team { display: flex; flex-direction: column; }
  .team.off { opacity: 0.55; }
  .bot + .bot { border-top: 1px solid var(--hairline); }
  .row { display: flex; flex-wrap: wrap; align-items: center; gap: 12px; padding: 14px 16px; }
  .order { width: 24px; height: 24px; flex-shrink: 0; display: grid; place-items: center; border-radius: 50%; background: var(--surface-2); color: var(--muted); font-size: 12px; font-weight: 600; }
  .who { flex: 1 1 200px; min-width: 0; display: flex; flex-direction: column; gap: 2px; }
  .who.paused { opacity: 0.55; }
  .name { font-weight: 600; }
  .field { display: flex; flex-direction: column; gap: 4px; }
  .field select { width: 150px; }
  .always { width: 44px; text-align: center; }
  .edit { display: flex; flex-direction: column; gap: 8px; padding: 0 16px 16px 52px; }
  .edit textarea { width: 100%; padding: 10px 12px; resize: vertical; line-height: 1.5; }
  .actions { display: flex; align-items: center; gap: 8px; }
  .grow { flex: 1; }
</style>
