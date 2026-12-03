// Aviso sonoro discreto: o agente (no chat ou na esteira) está esperando uma ação sua.

import { accounts } from "./state/accounts.svelte";

let ctx: AudioContext | null = null;
let lastAt = 0;

/** Dois toques suaves de sino, subindo; avisos seguidos em menos de 1,5 s tocam uma vez só. */
export function chimeWaiting(): void {
  if (!accounts.flags.sound_effects) return;
  const now = Date.now();
  if (now - lastAt < 1500) return;
  lastAt = now;
  let audio: AudioContext;
  try {
    audio = ctx ??= new AudioContext();
  } catch {
    return; // sem áudio disponível: o aviso não pode derrubar quem chamou
  }
  // Só agenda com o áudio rodando: suspenso, o relógio para e os toques sairiam todos juntos depois.
  audio
    .resume()
    .then(() => {
      if (Date.now() - now > 1000) return; // liberou tarde demais: o aviso já perdeu a hora
      const start = audio.currentTime + 0.02;
      note(audio, 659.25, start); // Mi5
      note(audio, 987.77, start + 0.14); // Si5
    })
    .catch(() => {});
}

function note(ctx: AudioContext, freq: number, at: number): void {
  const osc = ctx.createOscillator();
  const gain = ctx.createGain();
  osc.type = "sine";
  osc.frequency.value = freq;
  gain.gain.setValueAtTime(0, at);
  gain.gain.linearRampToValueAtTime(0.07, at + 0.012);
  gain.gain.exponentialRampToValueAtTime(0.0001, at + 0.9);
  osc.connect(gain).connect(ctx.destination);
  osc.start(at);
  osc.stop(at + 0.95);
}
