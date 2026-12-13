<script module>
  const guess = {
    pos: "колонка решила, что звали",
    false: "колонка сработала, но решила, что зря",
    near: "колонка насторожилась, но не сработала",
  };
</script>

<script>
  import { onMount, untrack } from "svelte";
  import { icon } from "#helpers/core.js";
  import {
    CLIP_LEAD_SEC,
    clipProb,
    clipStartSec,
    clipTriggerMs,
    clipTriggerSec,
    clipWhen,
    emptyWave,
    getCachedClip,
    preloadClip,
  } from "../TrainingRecords/records.js";
  import styles from "./RecordReview.module.css";

  let { clip, remaining, autoplay, archivePlaying, busy, onplay, onanswer } = $props();
  const initial = untrack(() => getCachedClip(clip));
  let audio = $state();
  let mediaSrc = $state(initial?.blobUrl || "");
  let bars = $state.raw(initial?.bars || emptyWave);
  let playing = $state(false);
  let wantPlay = $state(untrack(() => Boolean(autoplay)));
  let playbackError = $state(false);
  let duration = $state(initial?.duration || 0);
  let currentTime = $state(untrack(() => (initial ? clipStartSec(clip, initial.duration) : 0)));
  let seekedInitial = false;
  let disposed = false;

  let progress = $derived(duration ? Math.round(currentTime * bars.length / duration) : 0);
  let exactTrigger = $derived(clipTriggerMs(clip) !== null);
  let triggerSec = $derived(clipTriggerSec(clip, duration));
  let startSec = $derived(clipStartSec(clip, duration));
  let triggerPct = $derived(duration > 0 ? Math.max(0, Math.min(99.5, (triggerSec / duration) * 100)) : 0);
  // выделение: от старта прослушивания до конца записи
  let zoneStartSec = $derived(duration > 0 ? startSec : 0);
  let zoneLeftPct = $derived(duration > 0 ? (zoneStartSec / duration) * 100 : 0);
  let zoneWidthPct = $derived(duration > 0 ? Math.max(0, 100 - zoneLeftPct) : 0);

  onMount(() => {
    const media = audio;
    if (autoplay) wantPlay = true;
    if (initial) {
      if (autoplay && media?.readyState >= 1) handleMetadata();
    } else {
      void preloadClip(clip).then((loaded) => {
        if (disposed) return;
        bars = loaded.bars;
        duration = loaded.duration;
        if (!seekedInitial) currentTime = clipStartSec(clip, loaded.duration);
        mediaSrc = loaded.blobUrl;
      }).catch(() => {
        if (!disposed) playbackError = true;
      });
    }
    return () => {
      disposed = true;
      media?.pause();
    };
  });

  $effect(() => {
    if (archivePlaying) {
      wantPlay = false;
      audio?.pause();
    }
  });

  function applyInitialStart(dur) {
    if (seekedInitial) return;
    seekedInitial = true;
    const start = clipStartSec(clip, dur);
    if (start > 0 && Math.abs(audio.currentTime - start) > 0.05) {
      audio.currentTime = start;
    }
    currentTime = audio.currentTime;
  }

  function handleMetadata() {
    const dur = Number.isFinite(audio.duration) ? audio.duration : duration;
    duration = dur;
    applyInitialStart(dur);
    if (wantPlay && audio.paused) {
      void audio.play().catch(() => {});
    }
  }

  function handleEnded() {
    const dur = duration || audio.duration || 0;
    const start = clipStartSec(clip, dur);
    audio.currentTime = start;
    currentTime = start;
    if (wantPlay) {
      void audio.play().catch(() => {});
    } else {
      playing = false;
    }
  }

  function play() {
    wantPlay = true;
    if (mediaSrc && audio.readyState >= 1) {
      applyInitialStart(duration || audio.duration || 0);
      void audio.play().catch(() => {});
    }
  }

  function toggle() {
    if (audio.paused) {
      if (duration > 0 && audio.currentTime >= duration - 0.05) {
        audio.currentTime = startSec;
      }
      play();
    } else {
      wantPlay = false;
      audio.pause();
    }
  }

  function seek(event) {
    seekedInitial = true;
    audio.currentTime = Number(event.currentTarget.value);
    play();
  }

  function playFromZero() {
    seekedInitial = true;
    audio.currentTime = 0;
    play();
  }

  function handleKey(event) {
    if (event.defaultPrevented || event.repeat || event.altKey || event.ctrlKey || event.metaKey
        || event.target.closest?.("input, textarea, select, [contenteditable]")) return;
    if (event.key === "1") onanswer("pos");
    else if (event.key === "2") onanswer("false");
    else if (event.key === " " && !event.target.closest?.("button, a")) {
      event.preventDefault();
      toggle();
    }
  }
</script>

<svelte:window onkeydown={handleKey} />

<div class={styles.player}>
  <div class={styles.head}>
    <span class="chip k-{clip.kind} {styles.guess}">{guess[clip.kind]}{clipProb(clip) ? ` · ${clipProb(clip)}%` : ""}</span>
    {#if duration > 0}
      <span class="chip {styles.triggerChip}">триггер {exactTrigger ? "" : "~"}{triggerSec.toFixed(1)} с</span>
    {/if}
    <span class="spacer"></span>
    <span class="muted">{clipWhen(clip)} · осталось {remaining}</span>
  </div>
  <audio
    bind:this={audio}
    bind:currentTime
    bind:duration
    src={mediaSrc || undefined}
    preload="auto"
    onloadedmetadata={handleMetadata}
    onended={handleEnded}
    onplaying={() => { playing = true; playbackError = false; onplay(); }}
    onpause={() => { playing = false; }}
    onerror={() => { if (mediaSrc) playbackError = true; }}
  ></audio>
  <div class={styles.controls}>
    <button class="np-play" type="button" aria-label={playing ? "Пауза" : "Прослушать"} onclick={toggle}>
      {@html icon(playing ? "pause" : "play", "solid")}
    </button>
    <div class={styles.wave}>
      {#if duration > 0}
        <div class={styles.triggerZone} style:left={`${zoneLeftPct}%`} style:width={`${zoneWidthPct}%`} aria-hidden="true"></div>
      {/if}
      {#each bars as height, index}
        <i aria-hidden="true" class:filled={index < progress} style:--height={height + "%"}></i>
      {/each}
      {#if duration > 0}
        <div class={styles.triggerMark} style:left={`${triggerPct}%`} aria-hidden="true"></div>
      {/if}
      <input type="range" aria-label="Позиция в записи" min="0" max={duration || 0} step="0.01"
        value={currentTime} disabled={!duration} oninput={seek}>
    </div>
    <span class={styles.time}>{currentTime.toFixed(1)} / {duration ? duration.toFixed(1) : "…"} с</span>
  </div>
  {#if startSec > 0.05}
    <div class={styles.metaRow}>
      <span class="muted">Старт с {startSec.toFixed(1)} с (за {CLIP_LEAD_SEC} с до триггера)</span>
      <button class="btn sm ghost" type="button" onclick={playFromZero}>Сначала (0.0 с)</button>
    </div>
  {/if}
  {#if playbackError}<p class="note err" role="status">Не удалось воспроизвести запись.</p>{/if}
  <b class={styles.question}>Было слово «Джарвис»?</b>
  <div class={styles.answers}>
    <button class="btn primary" type="button" disabled={busy} onclick={() => onanswer("pos")}>Да, было <kbd>1</kbd></button>
    <button class="btn" type="button" disabled={busy} onclick={() => onanswer("false")}>Нет <kbd>2</kbd></button>
  </div>
  <div class={styles.actions}>
    <button class="btn sm ghost" type="button" disabled={busy} onclick={() => onanswer("skip")}>Пропустить</button>
    <button class="btn sm ghost danger" type="button" disabled={busy} onclick={() => onanswer("delete")}>Не уверен — удалить</button>
  </div>
</div>
