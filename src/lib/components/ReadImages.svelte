<script module lang="ts">
  import { api } from "../api";
  import type { ReadImage } from "../tools";
  import type { PastedImage } from "../types";

  /** Leituras já carregadas (por leitura, não por arquivo); só as últimas ficam em memória. */
  const loaded = new Map<string, Promise<PastedImage | null>>();
  /** Cada imagem pode ter até ~13 MB em base64: guarda poucas. */
  const KEEP = 12;

  function load({ key, path }: ReadImage): Promise<PastedImage | null> {
    let image = loaded.get(key);
    if (!image) {
      // Falhou (arquivo travado, disco indisponível): esquece, para tentar de novo na próxima vez.
      image = api.readImage(path).catch(() => {
        loaded.delete(key);
        return null;
      });
      loaded.set(key, image);
      if (loaded.size > KEEP) loaded.delete(loaded.keys().next().value!);
    }
    return image;
  }
</script>

<script lang="ts">
  interface Props {
    images: ReadImage[];
    /** Abre a imagem em tamanho grande. */
    onopen?: (image: PastedImage) => void;
  }
  let { images, onopen }: Props = $props();
</script>

<div class="images" role="group" aria-label="Imagens lidas pelo agente">
  {#each images as shot (shot.key)}
    {#await load(shot) then image}
      {#if image}
        <button type="button" class="image" title={shot.path} aria-label={`Ampliar a imagem ${image.name}`} onclick={() => onopen?.(image)}>
          <img src={`data:${image.media_type};base64,${image.data}`} alt={image.name} />
        </button>
      {/if}
    {/await}
  {/each}
</div>

<style>
  .images { display: flex; flex-wrap: wrap; gap: 8px; }
  .images:empty { display: none; }
  .image { padding: 0; border: 1px solid var(--border); border-radius: 10px; overflow: hidden; background: var(--bg); cursor: zoom-in; }
  .image img { display: block; max-width: 320px; max-height: 220px; object-fit: contain; }
  .image:hover { border-color: var(--border-strong); }
</style>
