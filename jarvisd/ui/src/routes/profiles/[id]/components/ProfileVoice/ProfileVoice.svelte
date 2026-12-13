<script module>
  const defaultVoices = { openai: "cedar", gemini: "Charon", chatgpt: "cove", grok: "rex" };
  const groupKeys = { gemini: "gemini_voice_groups", chatgpt: "chatgpt_voice_groups", grok: "grok_voice_groups" };
  const manualPreview = Symbol();
  const fallbackPreview = Symbol();
  // Голоса каталога Gemini 4 (с дефисом в ID) старые модели не знают.
  const isCatalogVoice = (id) => String(id || "").includes("-");
  const genders = { male: "мужской", female: "женский", neutral: "нейтральный" };
  const pitches = { low: "низкий", medium: "средний", high: "высокий" };
  let languageNames;
  try { languageNames = new Intl.DisplayNames(["ru"], { type: "language" }); } catch { /* старый браузер */ }
  function languageName(code) {
    if (!code) return "Другие";
    try { return languageNames?.of(code) || code; } catch { return code; }
  }
  function catalogNote(item) {
    return [genders[item.gender] || item.gender, pitches[item.pitch] && pitches[item.pitch] + " голос"].filter(Boolean).join(", ");
  }

  function voiceGroups(state, engine) {
    return state[groupKeys[engine] || "voice_groups"] || [];
  }
</script>

<script>
  import { onMount, untrack } from "svelte";
  import { SvelteMap } from "svelte/reactivity";
  import { api, icon, tip, toast, toastProgress } from "#helpers/core.js";
  import { reload, S } from "#state/panelState.js";
  import styles from "./ProfileVoice.module.css";
  import { ageRanges, paces, searchVoices, voiceAge } from "./voiceSearch.js";

  let { initial, onedit, previewModels, profileId = "" } = $props();
  const controller = new AbortController();
  const { signal } = controller;
  const initialProfile = untrack(() => initial);
  let draft = $state({ ...initialProfile });
  const ttsSelections = new Map([[initialProfile.ttsProvider, initialProfile.ttsVoice || ""]]);
  const pluginVoices = new SvelteMap();
  let engine = $state("");
  let ttsProvider = $state("");
  let ready = $state(false);
  let hasOptions = $state(false);
  let customVoices = $state.raw(S.live_voices);
  let elevenVoices = $state.raw(null);
  let elevenLoading = $state(false);
  let elevenError = $state("");
  let previewVoice = $state(null);
  let previewPhase = $state("");
  let previewRequest;
  let previewTimer;
  let previewProgressToast;
  const phaseLabels = {
    queued: "Ожидание предыдущей пробы…",
    checking_speaker: "Проверяю, свободна ли колонка…",
    checking_cache: "Проверяю сохранённый образец…",
    connecting: "Подключаю голосовой движок…",
    generating: "Генерирую образец — это может занять до 25 секунд…",
    playing: "Воспроизвожу на колонке…",
  };
  let catalogDialog = $state();
  let catalog = $state.raw(null);
  let catalogLoading = $state(false);
  let catalogError = $state("");
  let catalogQuery = $state("");
  let catalogLang = $state("ru-RU");
  let catalogGender = $state("");
  let catalogPitch = $state("");
  let catalogPace = $state("");
  let likes = $state.raw(S.settings?.gemini_voice_likes || []);
  let likeBusy = $state(false);
  let catalogAge = $state("");
  let catalogLangTouched = false;
  let filtersOpen = $state(false);
  let catalogLimit = $state(60);
  let catalogRequest;
  let wake = $state.raw(null);
  let wakeBusy = $state(false);
  let wakeTimer;
  let name = $state("");
  let prompt = $state("");
  let savingVoice = $state(false);

  let classic = $derived(engine === "classic");
  let eleven = $derived(ttsProvider === "elevenlabs");
  let noneTts = $derived(classic && ttsProvider === "none");
  let pluginTts = $derived(classic && !eleven && !noneTts && ttsProvider !== "openai");
  let pluginVoicesState = $derived(pluginVoices.get(ttsProvider));
  let selected = $derived(classic || eleven ? draft.ttsVoice : draft.voice);
  let groups = $derived(voiceGroups(S, classic ? ttsProvider : engine).map((group) => ({
    name: group.name,
    items: group.voices.map((item) => ({ id: item.ID, name: item.name || item.ID, note: item.Note })),
  })));
  let gemini = $derived(engine === "gemini");
  let fallbackVoices = $derived(gemini
    ? voiceGroups(S, "gemini").flatMap((group) => group.voices).filter((item) => !isCatalogVoice(item.ID))
    : []);
  // Как ядро: свой запасной голос, иначе основной, а русский — похожим классическим.
  let fallbackVoice = $derived(draft.voiceFallback
    || (isCatalogVoice(draft.voice) ? (String(draft.voice).includes("podcaster") ? "Sulafat" : "Charon") : draft.voice || "Charon"));
  let catalogLangs = $derived.by(() => {
    const counts = new Map();
    for (const item of catalog || []) counts.set(item.lang, (counts.get(item.lang) || 0) + 1);
    return [...counts].map(([code, count]) => ({ code, count, name: languageName(code) }))
      .sort((a, b) => (b.code === "ru-RU") - (a.code === "ru-RU") || a.name.localeCompare(b.name, "ru"));
  });
  let catalogSearch = $derived(searchVoices(catalog || [], catalogQuery,
    { lang: catalogLang, gender: catalogGender, pitch: catalogPitch, age: catalogAge, pace: catalogPace }));
  let catalogShown = $derived(catalogSearch.items);
  let activeFilters = $derived([catalogLang, catalogGender, catalogAge, catalogPitch, catalogPace].filter(Boolean).length);
  let likedIds = $derived(new Set(likes.map((item) => item.id)));
  let likedItems = $derived(likes.map((item) => ({ id: item.id, name: item.name || item.id, note: item.note, liked: true })));
  // Голос, выбранный в каталоге, показываем в общей сетке, даже если его нет в коротком списке.
  let catalogPick = $derived.by(() => {
    if (!gemini || !isCatalogVoice(draft.voice)) return null;
    if (voiceGroups(S, "gemini").some((group) => group.voices.some((item) => item.ID === draft.voice))) return null;
    if (likedIds.has(draft.voice)) return null;
    const meta = catalog?.find((item) => item.id === draft.voice);
    return { id: draft.voice, name: meta?.name || draft.voice, note: meta ? catalogNote(meta) : "из каталога Gemini 4" };
  });
  let customItems = $derived(customVoices.map((item) => ({ id: item.id, name: item.name, note: item.prompt, custom: true })));

  onMount(() => {
    if (profileId) void loadWake();
    return () => {
    clearTimeout(wakeTimer);
    catalogRequest?.abort();
    controller.abort();
    previewRequest?.abort();
    clearInterval(previewTimer);
    previewProgressToast?.clear();
    previewPhase = "";
    if (previewRequest) void api("POST", "/api/preview/cancel", {}).catch(() => {});
    };
  });

  export function configure(nextEngine, provider, available, optionsExist) {
    if (engine !== nextEngine || ttsProvider !== provider || !available) {
      previewRequest?.abort();
      if (previewRequest) void api("POST", "/api/preview/cancel", {}).catch(() => {});
      clearInterval(previewTimer);
      previewProgressToast?.clear();
      previewProgressToast = undefined;
      previewVoice = null;
      previewPhase = "";
    }
    engine = nextEngine;
    ttsProvider = provider;
    ready = available;
    hasOptions = optionsExist;
    if (!available) return;
    if (nextEngine === "classic" || nextEngine === "eleven_realtime") {
      choose(ttsSelections.get(provider) || "", false);
    }
    if (provider === "elevenlabs") {
      if (elevenVoices === null && !elevenError) void refreshEleven();
      return;
    }
    if (nextEngine === "classic" && provider === "none") {
      return;
    }
    if (nextEngine === "classic" && provider !== "openai") {
      void loadPluginVoices(provider);
      return;
    }
    selectDefaultVoice(false);
  }

  function selectDefaultVoice(dirty) {
    if (engine === "openai" && customVoices.some((item) => item.id === draft.voice)) return;
    if (engine === "gemini" && isCatalogVoice(draft.voice)) return;
    const current = String(selected || "").toLowerCase();
    const match = voiceGroups(S, classic ? ttsProvider : engine).flatMap((group) => group.voices)
      .find((item) => item.ID.toLowerCase() === current);
    choose(match?.ID || (classic ? "alloy" : defaultVoices[engine] || "cedar"), dirty);
  }

  export async function refreshEleven() {
    if (!ready || ttsProvider !== "elevenlabs" || elevenLoading) return;
    elevenLoading = true;
    elevenError = "";
    try {
      const data = await api("GET", "/api/elevenlabs/voices", undefined, { signal });
      elevenVoices = (data.voices || []).map((item) => ({
        id: item.voice_id,
        name: item.name,
        note: [item.category, item.labels?.language].filter(Boolean).join(" · "),
      }));
    } catch (error) {
      if (!signal.aborted) elevenError = error.message;
    } finally {
      elevenLoading = false;
    }
  }

  async function loadPluginVoices(provider) {
    if (pluginVoices.has(provider)) return;
    pluginVoices.set(provider, { loading: true, items: [] });
    try {
      const { voices } = await api("GET", "/api/tts/voices?provider=" + encodeURIComponent(provider), undefined, { signal });
      const items = new Map();
      for (const item of voices || []) {
        const id = item.id || item.voice_id || item.ID;
        if (id) items.set(id, { id, name: item.name || id, note: item.note || item.Note });
      }
      pluginVoices.set(provider, { items: [...items.values()] });
    } catch (error) {
      if (!signal.aborted) pluginVoices.set(provider, { error: error.message });
    }
  }

  function choose(id, dirty = true) {
    if (engine === "classic" || engine === "eleven_realtime") {
      ttsSelections.set(ttsProvider, id);
      if (draft.ttsVoice === id) return;
      draft.ttsVoice = id;
      onedit({ tts_voice: id }, dirty);
    } else {
      if (draft.voice === id) return;
      draft.voice = id;
      onedit({ voice: id }, dirty);
    }
  }

  async function preview(id, trigger = id, label = id, override = {}) {
    previewRequest?.abort();
    previewProgressToast?.clear();
    clearInterval(previewTimer);
    const request = new AbortController();
    const caption = String(label || "").trim();
    const formatStatus = (text) => (caption ? `${caption}: ${text}` : text);
    const notice = toastProgress(formatStatus(phaseLabels.queued));
    previewRequest = request;
    previewProgressToast = notice;
    previewVoice = trigger;
    previewPhase = "queued";
    let lastPhase = "queued";
    try {
      let polling = false;
      const poll = async () => {
        if (polling || request.signal.aborted || previewRequest !== request) return;
        polling = true;
        try {
          const status = await api("GET", "/api/preview/status", undefined, { signal: request.signal });
          const voiceMatches = !id || String(status.voice || "").toLowerCase() === String(id).toLowerCase();
          if (previewRequest === request && voiceMatches && phaseLabels[status.phase]
              && status.phase !== lastPhase) {
            lastPhase = status.phase;
            previewPhase = status.phase;
            notice.update(formatStatus(phaseLabels[status.phase]));
          }
        } catch { /* The main preview request shows any actionable error. */ }
        finally { polling = false; }
      };
      previewTimer = setInterval(poll, 450);
      const response = await api("POST", "/api/preview", { voice: id, engine, ...previewModels(engine), ...override }, { signal: request.signal });
      if (previewRequest === request && !response.interrupted) {
        notice.finish(response.cached ? "Образец из кеша прозвучал на колонке" : "Голос записан в кеш и прозвучал на колонке");
      }
    } catch (error) {
      if (!request.signal.aborted && previewRequest === request) notice.finish(error.message, true);
    } finally {
      if (previewRequest === request) {
        clearInterval(previewTimer);
        previewTimer = undefined;
        previewRequest = undefined;
        previewProgressToast = undefined;
        previewVoice = null;
        previewPhase = "";
        notice.clear();
      }
    }
  }

  async function syncCustomVoices() {
    try {
      await reload();
      if (!signal.aborted) customVoices = S.live_voices;
    } catch (error) {
      if (!signal.aborted) toast(error.message, true);
    }
  }

  async function createVoice(event) {
    event.preventDefault();
    if (savingVoice) return;
    savingVoice = true;
    const previous = draft.voice;
    const values = { name: name.trim(), prompt: prompt.trim() };
    try {
      const { id } = await api("POST", "/api/voices", values, { signal });
      customVoices = [...customVoices, { id, ...values }];
      if (engine === "openai" && draft.voice === previous) choose(id);
      toast("Голос создан — послушайте его кнопкой рядом");
      await syncCustomVoices();
    } catch (error) {
      if (!signal.aborted) toast(error.message, true);
    } finally {
      savingVoice = false;
    }
  }

  async function deleteVoice(id) {
    if (savingVoice || !confirm("Удалить этот голос из списка?")) return;
    savingVoice = true;
    try {
      await api("DELETE", "/api/voices?id=" + encodeURIComponent(id), undefined, { signal });
      customVoices = customVoices.filter((item) => item.id !== id);
      if (engine === "openai" && draft.voice === id) selectDefaultVoice(true);
      await syncCustomVoices();
    } catch (error) {
      if (!signal.aborted) toast(error.message, true);
    } finally {
      savingVoice = false;
    }
  }

  function openCatalog() {
    catalogDialog?.showModal();
    void loadCatalog();
  }

  // Каждый раз свежий список прямо из API Gemini, без кеша.
  async function loadCatalog() {
    catalogRequest?.abort();
    const request = new AbortController();
    catalogRequest = request;
    catalogLoading = true;
    catalogError = "";
    try {
      const { voices } = await api("GET", "/api/gemini/voices", undefined, { signal: request.signal });
      // Голоса без дефиса — те же классические, они уже есть в общем списке.
      catalog = (voices || []).filter((item) => isCatalogVoice(item.id));
      if (catalogLang && !catalog.some((item) => item.lang === catalogLang)) catalogLang = "";
      catalogLimit = 60;
    } catch (error) {
      if (!request.signal.aborted) catalogError = error.message;
    } finally {
      if (catalogRequest === request) catalogLoading = false;
    }
  }

  function resetFilters() {
    catalogLang = "";
    catalogLangTouched = true;
    catalogGender = "";
    catalogAge = "";
    catalogPitch = "";
    catalogPace = "";
    catalogLimit = 60;
  }

  // Понравившиеся голоса каталога хранятся в общих настройках и видны во всех профилях Gemini.
  async function toggleLike(id, meta) {
    if (likeBusy) return;
    const liked = likedIds.has(id);
    const next = liked ? likes.filter((item) => item.id !== id)
      : [...likes, { id, name: meta?.name || id, note: meta ? [catalogNote(meta), voiceAge(meta) && voiceAge(meta) + " лет", languageName(meta.lang)].filter(Boolean).join(", ") : "" }];
    likeBusy = true;
    try {
      await api("PUT", "/api/settings", { gemini_voice_likes: next }, { signal });
      likes = next;
      if (S.settings) S.settings.gemini_voice_likes = next;
      toast(liked ? "Голос убран из понравившихся" : "Голос добавлен в понравившиеся");
    } catch (error) {
      if (!signal.aborted) toast(error.message, true);
    } finally {
      likeBusy = false;
    }
  }

  function pickCatalog(id) {
    choose(id);
    catalogDialog?.close();
  }

  function wakeQuery() {
    return "?profile=" + encodeURIComponent(profileId);
  }

  async function loadWake() {
    clearTimeout(wakeTimer);
    try {
      wake = await api("GET", "/api/wake-replies" + wakeQuery(), undefined, { signal });
      if (wake?.running) wakeTimer = setTimeout(() => void loadWake(), 1200);
    } catch {
      if (!signal.aborted) wakeTimer = setTimeout(() => void loadWake(), 3000);
    }
  }

  async function wakeAction(method, path, message) {
    if (wakeBusy) return;
    wakeBusy = true;
    try {
      wake = await api(method, path + wakeQuery(), undefined, { signal });
      if (message) toast(typeof message === "function" ? message(wake) : message);
      if (wake?.running) wakeTimer = setTimeout(() => void loadWake(), 1000);
    } catch (error) {
      if (!signal.aborted) toast(error.message, true);
    } finally {
      wakeBusy = false;
    }
  }

  function generateWake() {
    const missing = Math.max(0, (wake?.total || 12) - (wake?.ready || 0));
    if (!confirm(`Сгенерировать ${missing} коротких фраз голосом «${wake?.voice}» через ${wake?.engine_name}? Это потратит запросы и может задеть лимит. На лимите генерация остановится, готовые фразы сохранятся.`)) return;
    void wakeAction("POST", "/api/wake-replies/generate", (next) => next?.running ? "Генерация откликов запущена" : "Все отклики уже готовы");
  }

  function clearWake() {
    if (!confirm("Очистить быстрые отклики этого ассистента?")) return;
    void wakeAction("DELETE", "/api/wake-replies", "Отклики очищены");
  }

  function chooseFallback(id) {
    if ((draft.voiceFallback || "") === id) return;
    draft.voiceFallback = id;
    onedit({ voice_fallback: id });
  }

  function changeVolume(event) {
    const volume = event.currentTarget.valueAsNumber;
    if (volume === draft.volume) return;
    draft.volume = volume;
    onedit({ volume });
  }
</script>

{#snippet options(items, more = false)}
  <div class="voices">
    {#each items as item (item.id)}
      <div class="voice {styles.voice}" class:on={selected === item.id} data-v={item.id}>
        <button class="vn {styles.choice}" type="button" aria-label={"Выбрать голос " + item.name}
          aria-pressed={selected === item.id} onclick={() => choose(item.id)}>
          <b>{item.name}</b><small>{item.note || ""}</small>
        </button>
        <button class="ib {styles.action}" type="button" data-play={item.id}
          title={previewVoice === item.id ? (previewPhase === "playing" ? "Говорит на колонке" : "Готовлю образец на колонке…") : "Послушать на колонке"}
          aria-label={previewVoice === item.id ? (previewPhase === "playing" ? "Воспроизводится голос " : "Готовится голос ") + item.name : "Послушать голос " + item.name} aria-busy={previewVoice === item.id}
          disabled={previewVoice === item.id} onclick={() => preview(item.id, item.id, item.name)}>
          {#if previewVoice === item.id && previewPhase === "playing"}
            <span class={styles.equalizer} aria-hidden="true"><i></i><i></i><i></i></span>
          {:else if previewVoice === item.id}
            <span class={styles.spinner} aria-hidden="true"></span>
          {:else}
            {@html icon("play", "solid")}
          {/if}
        </button>
        {#if item.liked}
          <button class="ib liked {styles.action}" type="button" title="Убрать из понравившихся"
            aria-label={"Убрать из понравившихся " + item.name} disabled={likeBusy} onclick={() => toggleLike(item.id)}>
            {@html icon("heart")}
          </button>
        {/if}
        {#if item.custom}
          <button class="ib {styles.action}" type="button" data-delv={item.id} title="Удалить голос"
            aria-label={"Удалить голос " + item.name} disabled={savingVoice} onclick={() => deleteVoice(item.id)}>
            {@html icon("x")}
          </button>
        {/if}
      </div>
    {/each}
    {#if more}
      <button class="voice {styles.more}" type="button" onclick={openCatalog}>
        <span class="vn"><b>Другие голоса</b><small>весь каталог Gemini 4, с пробой</small></span>
        {@html icon("right")}
      </button>
    {/if}
  </div>
{/snippet}

<section class="sec" id="profile-voice">
  <div class="sec-h">
    <h2>Голос</h2>
    <p>Кнопка рядом с голосом — колонка скажет им пробную фразу. Первый раз это около цента, дальше фраза играет с самой колонки бесплатно</p>
  </div>
  <div class="sec-b">
    <div id="voices" class="vgroups">
      {#if !ready}
        <p class="note">{hasOptions ? "Выберите движок в разделе «Мозг»." : "Голос появится после настройки плагина."}</p>
      {:else if eleven}
        {#if elevenLoading}
          <p class="note" role="status">Загружаю голоса вашего аккаунта ElevenLabs…</p>
        {:else if elevenError}
          <p class="err" role="status">{elevenError}</p>
        {:else if elevenVoices?.length}
          {@render options(elevenVoices)}
        {:else}
          <p class="note">В аккаунте нет доступных голосов.</p>
        {/if}
      {:else if noneTts}
        <p class="note">Озвучка отключена: команды подтверждаются короткими звуковыми сигналами.</p>
      {:else if pluginTts}
        {#if !pluginVoicesState || pluginVoicesState.loading}
          <p class="note" role="status">Загружаю голоса плагина…</p>
        {:else if pluginVoicesState.error}
          <p class="err" role="status">{pluginVoicesState.error}</p>
        {:else if pluginVoicesState.items.length}
          {@render options(pluginVoicesState.items)}
        {:else}
          <p class="note">Плагин не передал список голосов. Введите ID голоса ниже или оставьте пустым.</p>
        {/if}
      {:else}
        {#if engine === "openai" && customItems.length}
          <div class="vgroup"><div class="gh">Мои голоса</div>{@render options(customItems)}</div>
        {/if}
        {#each groups as group, index}
          {@const catalogGroup = gemini && group.items.some((item) => isCatalogVoice(item.id))}
          <div class="vgroup"><div class="gh">{group.name}</div>
            {@render options(catalogGroup && catalogPick ? [...group.items, catalogPick] : group.items, catalogGroup)}</div>
          {#if catalogGroup && likedItems.length}
            <div class="vgroup"><div class="gh">Понравившиеся · только Gemini 4 Live</div>{@render options(likedItems)}</div>
          {/if}
        {/each}
      {/if}
    </div>
    {#if ready && gemini}
      <div class="row">
        <div class="f half">
          <label for="p-voice-fallback">Голос на Gemini 3.x и 2.5 {@html tip("Когда у Gemini 4 Live кончится лимит, Джарвис перейдёт на следующую отмеченную модель и будет говорить этим голосом. Русские голоса там не работают.")}</label>
          <select id="p-voice-fallback" value={draft.voiceFallback || ""} onchange={(event) => chooseFallback(event.currentTarget.value)}>
            <option value="">{isCatalogVoice(draft.voice) ? `Похожий на основной (${fallbackVoice})` : "Тот же, что основной"}</option>
            {#each fallbackVoices as item (item.ID)}
              <option value={item.ID}>{item.name || item.ID}{item.Note ? " — " + item.Note : ""}</option>
            {/each}
          </select>
        </div>
        <button class="btn" type="button" aria-busy={previewVoice === fallbackPreview}
          disabled={previewVoice === fallbackPreview}
          onclick={() => preview(fallbackVoice, fallbackPreview, fallbackVoice, { live_model: "gemini-3.8-live" })}>
          {#if previewVoice === fallbackPreview && previewPhase === "playing"}
            <span class={styles.equalizer} aria-hidden="true"><i></i><i></i><i></i></span>
          {:else if previewVoice === fallbackPreview}
            <span class={styles.spinner} aria-hidden="true"></span>
          {/if}
          Послушать
        </button>
      </div>
    {/if}
    {#if profileId && ready && !noneTts && wake}
      {@const missingWake = Math.max(0, (wake.total || 12) - (wake.ready || 0))}
      <div class="f">
        <span class="lbl">Быстрый отклик {@html tip("Сразу после «Джарвис» колонка говорит «слушаю», «угу» или другую короткую фразу этим голосом, пока подключается движок. Фразы генерируются один раз и лежат на колонке.")}</span>
        <div class="{styles.wake}">
          <span>
            {#if wake.running}
              Генерирую: <b>{wake.done} из {wake.total}</b>
            {:else}
              Готово <b>{wake.ready} из {wake.total}</b> фраз
            {/if}
            <small>{wake.engine_name} · {wake.voice}</small>
          </span>
          {#if wake.running}
            <button class="btn sm ghost" type="button" disabled={wakeBusy}
              onclick={() => void wakeAction("POST", "/api/wake-replies/cancel", "Останавливаю генерацию")}>Остановить</button>
          {:else if wake.can_generate}
            {#if missingWake > 0}
              <button class="btn sm" type="button" disabled={wakeBusy} onclick={generateWake}>
                {wake.ready > 0 ? `Догенерировать (${missingWake})` : `Сгенерировать (${missingWake})`}
              </button>
            {/if}
            {#if wake.ready > 0}
              <button class="btn sm ghost" type="button" disabled={wakeBusy} onclick={clearWake}>Очистить</button>
            {/if}
          {/if}
        </div>
        {#if wake.error}<p class="err" role="alert">{wake.error}</p>{/if}
        {#if !wake.can_generate && wake.missing}<p class="note">{wake.missing}</p>{/if}
        {#if (classic || eleven ? draft.ttsVoice : draft.voice) !== (classic || eleven ? initialProfile.ttsVoice : initialProfile.voice)}
          <p class="note">Отклики делаются сохранённым голосом: сначала сохраните профиль.</p>
        {/if}
        {#if S.settings?.wake_reply_enabled === false}
          <p class="note">Быстрый отклик выключен на странице «Колонка».</p>
        {/if}
      </div>
    {/if}
    {#if ready && pluginTts}
      <div id="p-tts-voice-box" class="row">
        <div class="f half">
          <label for="p-tts-voice-custom">ID голоса (или оставьте пустым по умолчанию)</label>
          <input id="p-tts-voice-custom" type="text" maxlength="128" value={draft.ttsVoice}
            placeholder="Например, голос из плагина" autocomplete="off"
            oninput={(event) => choose(event.currentTarget.value.trim())}>
        </div>
        <button class="btn" id="p-tts-voice-test" type="button" aria-busy={previewVoice === manualPreview}
          disabled={previewVoice === manualPreview}
          onclick={() => preview(draft.ttsVoice, manualPreview, draft.ttsVoice)}>
          {#if previewVoice === manualPreview && previewPhase === "playing"}
            <span class={styles.equalizer} aria-hidden="true"><i></i><i></i><i></i></span>
          {:else if previewVoice === manualPreview}
            <span class={styles.spinner} aria-hidden="true"></span>
          {/if}
          Послушать
        </button>
      </div>
    {/if}
    <details id="v-custom" class:hidden={!ready || engine !== "openai"}>
      <summary>Создать свой голос по описанию</summary>
      <form class="inner" onsubmit={createVoice}>
        <div class="f">
          <label for="v-name">Название</label>
          <input type="text" id="v-name" placeholder="Например, Бархатный" bind:value={name}>
        </div>
        <div class="f">
          <label for="v-prompt">Описание {@html tip("Тембр, возраст, манера, темп, эмоции. Подражать конкретным людям и персонажам OpenAI не даёт, но описать манеру можно. Создание бесплатное.")}</label>
          <textarea id="v-prompt" placeholder="Низкий спокойный мужской голос, лет сорока, говорит неторопливо, с лёгкой иронией…" bind:value={prompt}></textarea>
        </div>
        <div><button class="btn" id="v-create" type="submit" disabled={savingVoice}>Создать голос</button></div>
      </form>
    </details>
    <div class="f">
      <label for="p-vol">Громкость голоса {@html tip("Насколько голос Джарвиса громче или тише остального звука колонки. Общая громкость колонки — на главной: голос меняется вместе с ней мягче. Голосом: «Джарвис, громче/тише».")}<b id="p-vol-v" class="val">{draft.volume}%</b></label>
      <input type="range" id="p-vol" min="10" max="100" step="5" value={draft.volume} oninput={changeVolume}>
      {#if initial.elevenOutput}
        <label class="sw">
          <input type="checkbox" checked={Boolean(draft.elevenVolumeBoost ?? initial.elevenVolumeBoost)}
            onchange={(event) => {
              draft.elevenVolumeBoost = event.currentTarget.checked;
              onedit({ eleven_volume_boost: draft.elevenVolumeBoost });
            }}>
          <span class="tr"></span>Усиление ElevenLabs ×2
        </label>
        {#if draft.elevenVolumeBoost ?? initial.elevenVolumeBoost}
          <small>Громкость с усилением: {draft.volume * 2}% до ночного ограничения.</small>
        {/if}
      {/if}
    </div>
  </div>
</section>

{#snippet filterChips(title, items, value, set)}
  <div class={styles.filterGroup} role="group" aria-label={title}>
    <span class="lbl">{title}</span>
    <div class={styles.chips}>
      {#each items as [id, label] (id)}
        <button type="button" class={[styles.opt, value === id && styles.optOn]} aria-pressed={value === id}
          onclick={() => { set(id); catalogLimit = 60; }}>{label}</button>
      {/each}
    </div>
  </div>
{/snippet}

<dialog class={styles.dialog} bind:this={catalogDialog} aria-labelledby="gemini-catalog-title"
  onclose={() => catalogRequest?.abort()}>
  <div class={styles.catalog}>
    <div class={styles.head}>
      <h2 id="gemini-catalog-title">Голоса Gemini 4</h2>
      <button class="ib" type="button" onclick={() => catalogDialog.close()} aria-label="Закрыть" title="Закрыть">{@html icon("x")}</button>
    </div>
    <p class="note">Список приходит прямо из Gemini при каждом открытии. По-русски без акцента говорят только русские голоса, остальные с акцентом своего языка. Проба отсюда не кешируется: каждая — запрос к Gemini 4 Live.</p>
    {#if catalog}
    <div class={styles.search}>
      <input type="text" placeholder="Опишите голос: жизнерадостный мужской…" bind:value={catalogQuery}
        aria-label="Поиск голоса по описанию"
        oninput={() => { catalogLimit = 60; if (!catalogLangTouched && catalogLang === "ru-RU") catalogLang = ""; }} autocomplete="off">
      <button class="btn" type="button" aria-expanded={filtersOpen} aria-controls="gemini-catalog-filters"
        onclick={() => { filtersOpen = !filtersOpen; }}>
        {@html icon("tune")}Фильтры{#if activeFilters}<span class={styles.badge}>{activeFilters}</span>{/if}
      </button>
    </div>
    {#if filtersOpen}
      <div class={styles.filterPanel} id="gemini-catalog-filters">
        <div class={styles.filterGroup}>
          <label class="lbl" for="gemini-catalog-lang">Язык</label>
          <select id="gemini-catalog-lang" bind:value={catalogLang} onchange={() => { catalogLimit = 60; catalogLangTouched = true; }}>
            <option value="">Все языки ({catalog.length})</option>
            {#each catalogLangs as lang (lang.code)}
              <option value={lang.code}>{lang.name} ({lang.count})</option>
            {/each}
          </select>
        </div>
        {@render filterChips("Пол", [["", "Любой"], ["male", "Мужской"], ["female", "Женский"]], catalogGender, (value) => { catalogGender = value; })}
        {@render filterChips("Возраст", [["", "Любой"], ...ageRanges.map((range) => [range.id, range.label])], catalogAge, (value) => { catalogAge = value; })}
        {@render filterChips("Тон", [["", "Любой"], ["low", "Низкий"], ["medium", "Средний"], ["high", "Высокий"]], catalogPitch, (value) => { catalogPitch = value; })}
        {@render filterChips("Темп речи", [["", "Любой"], ...paces.map((pace) => [pace.id, pace.label])], catalogPace, (value) => { catalogPace = value; })}
        {#if activeFilters}
          <div><button class="btn sm ghost" type="button" onclick={resetFilters}>Сбросить фильтры</button></div>
        {/if}
      </div>
    {/if}
    {/if}
    {#if catalogLoading}
      <p class="note" role="status">Спрашиваю у Gemini список голосов…</p>
    {:else if catalogError}
      <p class="err" role="alert">{catalogError}</p>
      <div><button class="btn sm" type="button" onclick={loadCatalog}>Повторить</button></div>
    {:else if catalog}
      <p class="meta">{`Найдено: ${catalogShown.length}`}{catalogSearch.understood.length
        ? ` · понял: ${catalogSearch.understood.join(", ")} · сверху самые похожие` : ""}</p>
      <div class={styles.list}>
        {#each catalogShown.slice(0, catalogLimit) as item (item.id)}
          {@const age = voiceAge(item)}
          <div class={[styles.row, draft.voice === item.id && styles.on]}>
            <button class="ib {styles.action}" type="button"
              title={previewVoice === item.id ? "Готовлю образец на колонке…" : "Послушать на колонке"}
              aria-label={"Послушать голос " + item.name} aria-busy={previewVoice === item.id}
              disabled={previewVoice === item.id}
              onclick={() => preview(item.id, item.id, item.name, { live_model: "gemini-4-live", no_cache: true })}>
              {#if previewVoice === item.id && previewPhase === "playing"}
                <span class={styles.equalizer} aria-hidden="true"><i></i><i></i><i></i></span>
              {:else if previewVoice === item.id}
                <span class={styles.spinner} aria-hidden="true"></span>
              {:else}
                {@html icon("play", "solid")}
              {/if}
            </button>
            <div class={styles.info}>
              <b>{item.name || item.id}</b>
              <small>{[languageName(item.lang), catalogNote(item), age && age + " лет", item.persona].filter(Boolean).join(" · ")}</small>
              {#if item.description}<small class={styles.desc}>{item.description}</small>{/if}
            </div>
            <button class={["ib", styles.action, likedIds.has(item.id) && "liked"]} type="button"
              title={likedIds.has(item.id) ? "Убрать из понравившихся" : "В понравившиеся: голос появится в выборе голоса"}
              aria-label={(likedIds.has(item.id) ? "Убрать из понравившихся " : "В понравившиеся ") + item.name}
              aria-pressed={likedIds.has(item.id)} disabled={likeBusy} onclick={() => toggleLike(item.id, item)}>
              {@html icon("heart")}
            </button>
            <button class="btn sm" class:primary={draft.voice === item.id} type="button"
              onclick={() => pickCatalog(item.id)}>{draft.voice === item.id ? "Выбран" : "Выбрать"}</button>
          </div>
        {:else}
          <p class="note">Ничего не нашлось.</p>
        {/each}
      </div>
      {#if catalogShown.length > catalogLimit}
        <div><button class="btn sm ghost" type="button" onclick={() => { catalogLimit += 60; }}>Показать ещё</button></div>
      {/if}
    {/if}
  </div>
</dialog>
