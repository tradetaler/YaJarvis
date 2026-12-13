<script>
  import { onMount } from "svelte";
  import { api, plural, toast } from "#helpers/core.js";
  import {
    ago,
    domain,
    formatConditionRu,
    formatStepRu,
    formatTriggerRu,
    stateText,
    svg,
  } from "./model.js";
  import RuleBuilder from "./RuleBuilder.svelte";

  const FILTERS = [
    ["all", "Все"],
    ["voice", "По голосу"],
    ["auto", "Автоматические"],
    ["manual", "Сцены и скрипты"],
  ];

  const SCENE_DOMAINS = new Set([
    "light", "switch", "input_boolean", "cover", "climate",
    "fan", "humidifier", "media_player", "lock", "vacuum",
  ]);

  let {
    entities = [],
    areas = [],
    haUrl = "",
    busyIds,
    scenarioCatalog = null,
    scenarioError = "",
    scenariosLoading = false,
    onretry = () => {},
    onopen = () => {},
    onpress = () => {},
    oncreated = () => {},
    onOpenSettings = () => {},
  } = $props();

  let automations = $derived(scenarioCatalog?.automations || []);
  let haRooms = $derived(scenarioCatalog?.rooms || []);
  let autosLoaded = $derived(scenarioCatalog !== null);
  let vosk = $state.raw(null);

  let filter = $state("all");
  let query = $state("");
  let showHidden = $state(false);

  // Режим конструктора: null | "rule" | "scene" | "ai"
  let creator = $state(null);
  let editingRule = $state(null);
  let confirmDeleteId = $state("");
  let deletingId = $state("");

  // Быстрая сцена
  let sceneName = $state("");
  let sceneFilter = $state("");
  let selected = $state({});
  let sceneBusy = $state(false);
  let sceneError = $state("");

  // ИИ
  let aiPrompt = $state("");
  let aiBusy = $state(false);
  let aiNote = $state("");
  let aiError = $state("");

  onMount(() => {
    const controller = new AbortController();
    api("GET", "/api/home-assistant/vosk", undefined, { signal: controller.signal })
      .then(data => { vosk = data.vosk || null; })
      .catch(() => {});
    return () => controller.abort();
  });

  let entityMap = $derived(new Map(entities.map((e) => [e.entity_id, e])));

  let mergedAutomations = $derived(
    automations.map((a) => {
      const live = entityMap.get(a.entity_id);
      return {
        ...a,
        state: live?.state ?? a.state,
        excluded: live ? live.excluded : a.excluded,
        last_triggered: live?.attributes?.last_triggered || a.last_triggered,
        entityObj: live || { entity_id: a.entity_id, state: a.state, name: a.name, excluded: a.excluded, attributes: {} },
        isVoice: (a.triggers || []).some((t) => t.kind === "phrases"),
      };
    }),
  );

  let manualEntities = $derived(
    entities.filter((e) => domain(e) === "scene" || domain(e) === "script"),
  );

  let hiddenCount = $derived(
    mergedAutomations.filter((a) => a.excluded).length
      + manualEntities.filter((e) => e.excluded).length,
  );

  let visibleAutomations = $derived.by(() => {
    const q = query.trim().toLowerCase();
    return mergedAutomations
      .filter((a) => showHidden || !a.excluded)
      .filter((a) => {
        if (filter === "manual") return false;
        if (filter === "voice" && !a.isVoice) return false;
        if (filter === "auto" && a.isVoice) return false;
        if (!q) return true;
        const phrasesHit = (a.triggers || []).some((t) =>
          (t.phrases || []).some((p) => p.toLowerCase().includes(q)),
        );
        const triggersHit = (a.triggers || []).some((t) =>
          formatTriggerRu(t, entityMap).toLowerCase().includes(q),
        );
        const stepsHit = (a.steps || []).some((s) =>
          formatStepRu(s, entityMap).toLowerCase().includes(q),
        );
        return a.name.toLowerCase().includes(q) || phrasesHit || triggersHit || stepsHit;
      })
      .sort((a, b) => Number(b.isVoice) - Number(a.isVoice) || a.name.localeCompare(b.name, "ru"));
  });

  let visibleManual = $derived.by(() => {
    if (filter === "voice" || filter === "auto") return [];
    const q = query.trim().toLowerCase();
    return manualEntities
      .filter((e) => showHidden || !e.excluded)
      .filter((e) => !q || e.name.toLowerCase().includes(q) || (e.area || "").toLowerCase().includes(q))
      .sort((a, b) => a.name.localeCompare(b.name, "ru"));
  });

  let counts = $derived.by(() => {
    const visAutos = mergedAutomations.filter((a) => showHidden || !a.excluded);
    const visManual = manualEntities.filter((e) => showHidden || !e.excluded);
    const voice = visAutos.filter((a) => a.isVoice).length;
    const auto = visAutos.length - voice;
    return {
      all: visAutos.length + visManual.length,
      voice,
      auto,
      manual: visManual.length,
    };
  });

  let sceneCandidates = $derived.by(() => {
    const q = sceneFilter.trim().toLowerCase();
    return entities
      .filter((e) => SCENE_DOMAINS.has(domain(e)) && !e.excluded)
      .filter((e) => !q || e.name.toLowerCase().includes(q) || (e.area || "").toLowerCase().includes(q))
      .sort((a, b) => (a.name || "").localeCompare(b.name || "", "ru"));
  });
  let pickedCount = $derived(Object.keys(selected).length);

  function openNewRule() {
    const wasEditing = Boolean(editingRule);
    editingRule = null;
    creator = creator === "rule" && !wasEditing ? null : "rule";
  }

  function openEditRule(a) {
    editingRule = a;
    creator = "rule";
    window.scrollTo?.({ top: 0, behavior: "smooth" });
  }

  async function onRuleSaved() {
    creator = null;
    editingRule = null;
    await oncreated?.();
  }

  async function confirmDelete(id) {
    if (!id || deletingId) return;
    deletingId = id;
    try {
      const res = await api("DELETE", `/api/home-assistant/automations/${encodeURIComponent(id)}`);
      toast(res?.message || "Сценарий удалён");
      confirmDeleteId = "";
      await oncreated?.();
    } catch (err) {
      toast(err.message, true);
    } finally {
      deletingId = "";
    }
  }

  function stateChoices(e) {
    const d = domain(e);
    if (d === "cover") return [["open", "Открыть"], ["closed", "Закрыть"]];
    if (d === "lock") return [["locked", "Запереть"], ["unlocked", "Отпереть"]];
    if (d === "vacuum") return [["start", "Убирать"], ["docked", "На базу"]];
    return [["on", "Включить"], ["off", "Выключить"]];
  }

  function defaultState(e) {
    const choices = stateChoices(e);
    const cur = choices.find(([v]) => v === e.state);
    return cur ? cur[0] : choices[0][0];
  }

  function togglePick(e) {
    const id = e.entity_id;
    if (id in selected) {
      const next = { ...selected };
      delete next[id];
      selected = next;
      return;
    }
    const pct = domain(e) === "light" && e.attributes?.brightness != null
      ? Math.max(1, Math.min(100, Math.round(e.attributes.brightness / 2.55)))
      : 100;
    selected = { ...selected, [id]: { state: defaultState(e), brightness_pct: pct } };
  }

  function patchPick(id, patch) {
    const cur = selected[id];
    if (!cur) return;
    selected = { ...selected, [id]: { ...cur, ...patch } };
  }

  async function createScene(ev) {
    ev.preventDefault();
    const name = sceneName.trim();
    if (!name || pickedCount === 0 || sceneBusy) return;
    sceneBusy = true;
    sceneError = "";
    try {
      const scene_entities = Object.entries(selected).map(([entity_id, cfg]) => {
        const entry = { entity_id, state: cfg.state };
        const ent = entities.find((x) => x.entity_id === entity_id);
        if (ent && domain(ent) === "light" && cfg.state === "on" && ent.attributes?.brightness != null) {
          entry.attributes = { brightness: Math.round(cfg.brightness_pct * 2.55) };
        }
        return entry;
      });
      const res = await api("POST", "/api/home-assistant/scenes", { scene_name: name, scene_entities });
      toast(res?.message || `Сцена «${name}» создана`);
      sceneName = "";
      sceneFilter = "";
      selected = {};
      creator = null;
      await oncreated?.();
    } catch (err) {
      sceneError = err.message;
      toast(err.message, true);
    } finally {
      sceneBusy = false;
    }
  }

  async function createWithAi(ev) {
    ev.preventDefault();
    const text = aiPrompt.trim();
    if (!text || aiBusy) return;
    aiBusy = true;
    aiError = "";
    aiNote = "";
    try {
      const res = await api("POST", "/api/say", {
        text: "Создай в Home Assistant сценарий: " + text,
        speak: false,
      });
      aiNote = res?.reply || res?.text || res?.message || "Готово";
      aiPrompt = "";
      toast("Сценарий создан");
      await oncreated?.();
    } catch (err) {
      aiError = err.message;
      toast(err.message, true);
    } finally {
      aiBusy = false;
    }
  }
</script>

<section class="hero-bar">
  <div class="cta-group">
    <button type="button" class="btn primary" onclick={openNewRule}>
      {@html svg("plus", "ti")} Создать сценарий «Если → То»
    </button>
    <button
      type="button"
      class={creator === "scene" ? "btn" : "btn ghost"}
      onclick={() => { editingRule = null; creator = creator === "scene" ? null : "scene"; }}
    >
      + Быстрая сцена
    </button>
    <button
      type="button"
      class={creator === "ai" ? "btn" : "btn ghost"}
      onclick={() => { editingRule = null; creator = creator === "ai" ? null : "ai"; }}
    >
      {@html svg("sparkles", "ti")} Описать словами (ИИ)
    </button>
  </div>

  {#if vosk}
    {#if vosk.ok}
      <span class="vosk-pill ok" title={"Vosk подключён: " + (vosk.url || "")}>
        {@html svg("mic", "ti")} Быстрые фразы Vosk активны
      </span>
    {:else}
      <button type="button" class="vosk-pill" onclick={() => onOpenSettings("Активаторы")}>
        {@html svg("mic", "ti")} Голосовые фразы работают · ускорить через Vosk →
      </button>
    {/if}
  {/if}
</section>

{#if creator === "rule"}
  {#key editingRule?.id || "new"}
    <RuleBuilder
      {entities}
      {areas}
      {haRooms}
      initial={editingRule}
      onclose={() => { creator = null; editingRule = null; }}
      onsaved={onRuleSaved}
    />
  {/key}
{:else if creator === "scene"}
  <form class="sub-card card" onsubmit={createScene}>
    <div class="sub-head">
      <div>
        <h3>Быстрая сцена (запомнить состояние устройств)</h3>
        <p>Выберите нужные устройства и их состояние — сцена запустится одной кнопкой или фразой «включи сцену …».</p>
      </div>
      <button type="button" class="btn ghost sm" onclick={() => creator = null}>Свернуть</button>
    </div>

    <div class="row">
      <div class="f grow">
        <label for="sc-name">Название сцены</label>
        <input id="sc-name" type="text" bind:value={sceneName} disabled={sceneBusy} placeholder="Например: Вечерний свет">
      </div>
      <div class="f grow">
        <label for="sc-search">Найти устройство</label>
        <input id="sc-search" type="text" bind:value={sceneFilter} disabled={sceneBusy} placeholder="Фильтр по названию или комнате">
      </div>
    </div>

    {#if sceneCandidates.length === 0}
      <p class="empty-inline">Подходящих устройств не найдено.</p>
    {:else}
      <div class="picks">
        {#each sceneCandidates as c (c.entity_id)}
          {@const picked = selected[c.entity_id]}
          <div class="pick" class:on={Boolean(picked)}>
            <label class="pick-h">
              <input type="checkbox" checked={Boolean(picked)} disabled={sceneBusy} onchange={() => togglePick(c)}>
              <span class="pick-n">
                <b>{c.name}</b>
                <small>{c.area ? `${c.area} · ` : ""}{stateText(c)}</small>
              </span>
            </label>
            {#if picked}
              <div class="pick-ctl">
                <select aria-label={"Состояние для " + c.name} value={picked.state} disabled={sceneBusy}
                  onchange={(ev) => patchPick(c.entity_id, { state: ev.currentTarget.value })}>
                  {#each stateChoices(c) as [val, label]}
                    <option value={val}>{label}</option>
                  {/each}
                </select>
                {#if domain(c) === "light" && picked.state === "on" && c.attributes?.brightness != null}
                  <label class="bri">
                    <span>{picked.brightness_pct}%</span>
                    <input type="range" min="1" max="100" value={picked.brightness_pct} disabled={sceneBusy}
                      oninput={(ev) => patchPick(c.entity_id, { brightness_pct: Number(ev.currentTarget.value) })}>
                  </label>
                {/if}
              </div>
            {/if}
          </div>
        {/each}
      </div>
    {/if}

    {#if sceneError}<p class="err" role="alert">{sceneError}</p>{/if}
    <div class="b-foot">
      <span class="muted">
        {pickedCount > 0 ? `Выбрано ${pickedCount} ${plural(pickedCount, "устройство", "устройства", "устройств")}` : "Отметьте хотя бы одно устройство"}
      </span>
      <button type="submit" class="btn primary" disabled={sceneBusy || !sceneName.trim() || pickedCount === 0}>
        {sceneBusy ? "Сохраняю…" : "Сохранить сцену"}
      </button>
    </div>
  </form>
{:else if creator === "ai"}
  <form class="sub-card card ai" onsubmit={createWithAi}>
    <div class="sub-head">
      <div>
        <h3>Создать сценарий с помощью ИИ</h3>
        <p>Опишите словами — Джарвис сам подберёт устройства и сохранит сценарий.</p>
      </div>
      <button type="button" class="btn ghost sm" onclick={() => creator = null}>Свернуть</button>
    </div>
    <div class="row nw">
      <input type="text" bind:value={aiPrompt} disabled={aiBusy}
        placeholder="Например: когда скажу «пора спать», выключи свет в зале и закрой шторы">
      <button type="submit" class="btn primary" disabled={aiBusy || !aiPrompt.trim()}>
        {aiBusy ? "Создаю…" : "Создать"}
      </button>
    </div>
    {#if aiNote}<p class="note">{aiNote}</p>{/if}
    {#if aiError}<p class="err" role="alert">{aiError}</p>{/if}
  </form>
{/if}

<div class="bar">
  <div class="search">
    {@html svg("search", "si")}
    <input type="text" bind:value={query} placeholder="Найти по названию, фразе или действию…" aria-label="Поиск сценариев">
    {#if query}
      <button type="button" class="clr" aria-label="Очистить поиск" onclick={() => query = ""}>{@html svg("x")}</button>
    {/if}
  </div>

  <div class="fchips" role="tablist" aria-label="Тип сценария">
    {#each FILTERS as [id, label] (id)}
      <button type="button" class="fchip" class:on={filter === id} role="tab" aria-selected={filter === id} onclick={() => filter = id}>
        {label}
        {#if autosLoaded || id === "manual"}
          <span>{counts[id]}</span>
        {:else if scenariosLoading}
          <span aria-label="Загружается">…</span>
        {/if}
      </button>
    {/each}
  </div>

  {#if hiddenCount > 0}
    <label class="sw">
      <input type="checkbox" bind:checked={showHidden}><span class="tr"></span>
      <span>Скрытые ({hiddenCount})</span>
    </label>
  {/if}
</div>

{#if scenarioError}
  <p class="banner-err" role="alert">Не удалось загрузить сценарии. {scenarioError} <button type="button" class="btn ghost sm" onclick={onretry}>Повторить</button></p>
{/if}

{#if !autosLoaded && !scenarioError && filter !== "manual" && visibleManual.length === 0}
  <div class="empty">
    <b>Загружаю сценарии…</b>
  </div>
{:else if (autosLoaded || filter === "manual") && visibleAutomations.length === 0 && visibleManual.length === 0}
  <div class="empty">
    <b>{counts.all === 0 ? "Сценариев пока нет" : "Ничего не нашлось"}</b>
    <p>{counts.all === 0 ? "Нажмите «+ Создать сценарий «Если → То»», чтобы настроить первое правило." : "Попробуйте сбросить поиск или выбрать другой фильтр."}</p>
  </div>
{:else}
  {#if visibleAutomations.length > 0}
    <div class="rule-list">
      {#each visibleAutomations as a (a.entity_id)}
        {@const on = a.state === "on"}
        {@const busy = busyIds.has(a.entity_id)}
        {@const trigList = a.triggers || []}
        {@const stepList = a.steps || []}
        <article class="rcard" class:off={!on} class:hidden-rule={a.excluded}>
          <header class="rc-top">
            <div class="rc-title">
              <span class="rc-kind" class:is-voice={a.isVoice}>
                {@html svg(a.isVoice ? "mic" : "bolt", "ti")}
                {a.isVoice ? "По голосу" : "Автоматический"}
              </span>
              <h3>{a.name}</h3>
              {#if a.excluded}<span class="tag-warn">скрыт от голоса</span>{/if}
            </div>

            <div class="rc-acts">
              <button type="button" class="btn sm" disabled={busy} onclick={() => onpress(a.entityObj, "trigger")}>
                {@html svg("play", "ti")} Запустить
              </button>

              {#if a.editable_visual}
                <button type="button" class="btn ghost sm" disabled={busy} onclick={() => openEditRule(a)}>
                  {@html svg("edit", "ti")} Изменить
                </button>
              {:else if haUrl}
                <a class="btn ghost sm" href={`${haUrl}/config/automation/edit/${encodeURIComponent(a.id || a.entity_id)}`} target="_blank" rel="noopener">
                  В Home Assistant {@html svg("ext", "ti")}
                </a>
              {/if}

              {#if a.editable}
                {#if confirmDeleteId === a.id}
                  <div class="del-confirm">
                    <span>Удалить?</span>
                    <button type="button" class="btn sm danger-btn" disabled={deletingId === a.id} onclick={() => confirmDelete(a.id)}>
                      {deletingId === a.id ? "…" : "Да"}
                    </button>
                    <button type="button" class="btn ghost sm" disabled={deletingId === a.id} onclick={() => confirmDeleteId = ""}>Нет</button>
                  </div>
                {:else}
                  <button type="button" class="btn ghost sm" title="Удалить сценарий" aria-label={"Удалить сценарий " + a.name} onclick={() => confirmDeleteId = a.id}>
                    {@html svg("trash", "ti")}
                  </button>
                {/if}
              {/if}

              <label class="sw" title={on ? "Отключить сценарий" : "Включить сценарий"}>
                <input
                  type="checkbox"
                  checked={on}
                  disabled={busy}
                  aria-label={(on ? "Отключить " : "Включить ") + a.name}
                  onchange={() => onpress(a.entityObj, on ? "turn_off" : "turn_on")}
                ><span class="tr"></span>
              </label>
            </div>
          </header>

          <div class="rc-flow">
            <div class="rc-col">
              <span class="rc-lbl">ЕСЛИ</span>
              {#if trigList.length === 0}
                <p class="rc-muted">Запуск вручную или из Home Assistant</p>
              {:else}
                <div class="rc-items">
                  {#each trigList as t, idx (idx)}
                    {#if t.kind === "phrases"}
                      <div class="rc-phrases">
                        {#each t.phrases as p (p)}
                          <span class="phrase-tag">«{p}»</span>
                        {/each}
                      </div>
                    {:else}
                      <div class="rc-line">{formatTriggerRu(t, entityMap)}</div>
                    {/if}
                  {/each}
                </div>
              {/if}

              {#if a.conditions?.length}
                <div class="rc-cond">
                  <span>Только если:</span> {a.conditions.map((c) => formatConditionRu(c, entityMap)).join(" · ")}
                </div>
              {/if}
            </div>

            <div class="rc-arrow" aria-hidden="true">→</div>

            <div class="rc-col">
              <span class="rc-lbl">ТО СДЕЛАТЬ</span>
              {#if stepList.length === 0}
                <p class="rc-muted">Действия заданы в Home Assistant</p>
              {:else}
                <ol class="rc-steps">
                  {#each stepList as s, idx (idx)}
                    <li>{formatStepRu(s, entityMap)}</li>
                  {/each}
                </ol>
              {/if}
            </div>
          </div>

          {#if a.last_triggered}
            <footer class="rc-foot">
              Последний запуск: {ago(a.last_triggered)}
            </footer>
          {/if}
        </article>
      {/each}
    </div>
  {/if}

  {#if visibleManual.length > 0}
    {#if visibleAutomations.length > 0 && filter === "all"}
      <h3 class="sec-title">Сцены и скрипты Home Assistant</h3>
    {/if}
    <div class="manual-grid">
      {#each visibleManual as e (e.entity_id)}
        {@const d = domain(e)}
        {@const busy = busyIds.has(e.entity_id)}
        <article class="mcard" class:hidden-rule={e.excluded}>
          <div class="mc-h">
            <span class="mc-type">{d === "scene" ? "Сцена" : "Скрипт"}</span>
            {#if e.area}<span class="mc-area">{e.area}</span>{/if}
          </div>
          <button type="button" class="mc-open" onclick={() => onopen(e)}>
            <b>{e.name}</b>
            {#if e.attributes?.last_triggered}<small>Запуск: {ago(e.attributes.last_triggered)}</small>{/if}
          </button>
          <div class="mc-acts">
            <button type="button" class="btn sm" disabled={busy} onclick={() => onpress(e, "turn_on")}>
              {@html svg("play", "ti")} Запустить
            </button>
            <button type="button" class="ib-cfg" title="Настроить для голоса" aria-label={"Настроить " + e.name} onclick={() => onopen(e)}>
              {@html svg("sliders", "ti")}
            </button>
          </div>
        </article>
      {/each}
    </div>
  {/if}
{/if}

<style>
  .hero-bar { display: flex; flex-wrap: wrap; align-items: center; justify-content: space-between; gap: 12px; margin-bottom: 18px; }
  .cta-group { display: flex; flex-wrap: wrap; align-items: center; gap: 8px; }
  .hero-bar :global(.ti), .sub-card :global(.ti), .rcard :global(.ti), .mcard :global(.ti) { width: 15px; height: 15px; flex: none; }

  .vosk-pill { display: inline-flex; align-items: center; gap: 6px; padding: 6px 12px; border-radius: 999px;
    border: 1px solid var(--line2); background: var(--card); color: var(--fg2); font-size: 12.5px; cursor: pointer; }
  .vosk-pill:hover { border-color: var(--line3); color: var(--fg); }
  .vosk-pill.ok { border-color: color-mix(in srgb, var(--ok) 40%, var(--line)); background: var(--ok-soft); color: var(--ok); cursor: default; }

  .sub-card { display: grid; gap: 14px; padding: 16px; border-radius: 16px; margin-bottom: 20px; }
  .sub-card.ai { background: radial-gradient(120% 90% at 0% 0%, color-mix(in srgb, var(--acc) 10%, transparent), transparent 60%), var(--card); }
  .sub-head { display: flex; justify-content: space-between; align-items: flex-start; gap: 12px; flex-wrap: wrap; }
  .sub-head h3 { margin: 0; font-size: 15px; }
  .sub-head p { margin: 3px 0 0; font-size: 13px; color: var(--fg2); }

  .grow { flex: 1; min-width: 220px; }
  .picks { display: grid; grid-template-columns: repeat(auto-fill, minmax(250px, 1fr)); gap: 8px; max-height: 280px; overflow-y: auto; padding-right: 4px; }
  .pick { display: grid; gap: 8px; padding: 10px 12px; border-radius: 12px; border: 1px solid var(--line); background: var(--bg); }
  .pick.on { border-color: var(--acc); background: color-mix(in srgb, var(--card) 85%, var(--acc)); }
  .pick-h { display: flex; align-items: flex-start; gap: 10px; cursor: pointer; }
  .pick-h input { margin-top: 3px; accent-color: var(--acc); flex: none; }
  .pick-n { display: grid; gap: 2px; min-width: 0; }
  .pick-n b { font-size: 13px; overflow-wrap: anywhere; }
  .pick-n small { font-size: 12px; color: var(--fg3); }
  .pick-ctl { display: flex; align-items: center; gap: 8px; }
  .pick-ctl select { height: 30px; font-size: 13px; width: auto; flex: none; }
  .bri { display: flex; align-items: center; gap: 6px; flex: 1; min-width: 0; font-size: 12px; color: var(--fg2); }
  .bri input { flex: 1; min-width: 60px; accent-color: var(--acc); }
  .b-foot { display: flex; align-items: center; justify-content: space-between; gap: 12px; flex-wrap: wrap; }
  .empty-inline { margin: 0; font-size: 13px; color: var(--fg3); }

  .bar { display: flex; flex-wrap: wrap; align-items: center; gap: 10px 14px; margin-bottom: 18px; }
  .search { position: relative; flex: 1 1 240px; max-width: 360px; }
  .search input { padding-left: 34px; padding-right: 30px; }
  .search :global(.si) { position: absolute; left: 10px; top: 50%; transform: translateY(-50%); width: 16px; height: 16px; color: var(--fg3); pointer-events: none; }
  .clr { position: absolute; right: 6px; top: 50%; transform: translateY(-50%); width: 24px; height: 24px; padding: 0; border: 0; border-radius: 6px;
    background: none; color: var(--fg3); display: grid; place-items: center; cursor: pointer; }
  .clr:hover { color: var(--fg); background: var(--raise); }
  .clr :global(.i) { width: 14px; height: 14px; }

  .fchips { display: flex; flex-wrap: wrap; gap: 6px; }
  .fchip { display: inline-flex; align-items: center; gap: 6px; height: 30px; padding: 0 12px; border-radius: 999px;
    border: 1px solid var(--line2); background: var(--card); color: var(--fg2); font: inherit; font-size: 13px; cursor: pointer; }
  .fchip:hover { color: var(--fg); border-color: var(--line3); }
  .fchip.on { background: var(--raise2); color: var(--fg); border-color: var(--fg3); }
  .fchip span { font-size: 12px; color: var(--fg3); font-variant-numeric: tabular-nums; }

  .banner-err { margin: 0 0 16px; padding: 10px 14px; border-radius: 10px; background: var(--bad-soft); color: var(--bad);
    border: 1px solid color-mix(in srgb, var(--bad) 40%, transparent); font-size: 13px; display: flex; align-items: center; gap: 10px; flex-wrap: wrap; }

  .rule-list { display: grid; gap: 12px; }
  .rcard { display: grid; gap: 12px; padding: 16px; border-radius: 16px; background: var(--card); border: 1px solid var(--line);
    transition: border-color .16s var(--ease); }
  .rcard:hover { border-color: var(--line3); }
  .rcard.off { opacity: .68; }
  .rcard.hidden-rule, .mcard.hidden-rule { border-style: dashed; }

  .rc-top { display: flex; justify-content: space-between; align-items: center; gap: 12px; flex-wrap: wrap; }
  .rc-title { display: flex; flex-wrap: wrap; align-items: center; gap: 8px; min-width: 0; }
  .rc-title h3 { margin: 0; font-size: 16px; font-weight: 600; line-height: 22px; overflow-wrap: anywhere; }
  .rc-kind { display: inline-flex; align-items: center; gap: 5px; font-size: 12px; padding: 2px 9px; border-radius: 999px;
    background: var(--raise); color: var(--fg2); }
  .rc-kind.is-voice { background: var(--acc-soft); color: var(--acc-ink); }
  .tag-warn { font-size: 11px; padding: 2px 8px; border-radius: 999px; background: var(--bad-soft); color: var(--bad); }

  .rc-acts { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }
  .del-confirm { display: inline-flex; align-items: center; gap: 6px; padding: 2px 6px; border-radius: 8px; background: var(--bad-soft); font-size: 12.5px; color: var(--bad); }
  .danger-btn { background: var(--bad); color: #1a0606; border-color: var(--bad); }

  .rc-flow { display: grid; grid-template-columns: minmax(0, 1fr) auto minmax(0, 1.25fr); gap: 12px 16px; align-items: start;
    padding: 12px 14px; border-radius: 12px; background: var(--bg); border: 1px solid var(--line); }
  .rc-arrow { align-self: center; font-size: 18px; color: var(--acc); font-weight: 700; }
  @media (max-width: 720px) {
    .rc-flow { grid-template-columns: minmax(0, 1fr); gap: 10px; }
    .rc-arrow { display: none; }
  }
  .rc-col { display: grid; gap: 6px; min-width: 0; }
  .rc-lbl { font-size: 11px; font-weight: 700; letter-spacing: .06em; color: var(--fg3); }
  .rc-muted { margin: 0; font-size: 13px; color: var(--fg3); }
  .rc-items { display: grid; gap: 6px; }
  .rc-line { font-size: 13.5px; color: var(--fg); line-height: 1.4; }
  .rc-phrases { display: flex; flex-wrap: wrap; gap: 6px; }
  .phrase-tag { padding: 3px 10px; border-radius: 999px; background: var(--acc-soft); color: var(--acc-ink);
    border: 1px solid color-mix(in srgb, var(--acc) 30%, transparent); font-size: 13px; font-weight: 500; }
  .rc-cond { font-size: 12.5px; color: var(--fg2); margin-top: 2px; }
  .rc-cond span { color: var(--fg3); }
  .rc-steps { margin: 0; padding-left: 18px; display: grid; gap: 4px; font-size: 13.5px; color: var(--fg); line-height: 1.4; }
  .rc-foot { font-size: 12px; color: var(--fg3); }

  .sec-title { margin: 24px 0 12px; font-size: 15px; font-weight: 600; color: var(--fg2); }
  .manual-grid { display: grid; grid-template-columns: repeat(auto-fill, minmax(230px, 1fr)); gap: 10px; }
  .mcard { display: grid; gap: 8px; padding: 14px; border-radius: 14px; background: var(--card); border: 1px solid var(--line); }
  .mc-h { display: flex; align-items: center; justify-content: space-between; gap: 6px; font-size: 11.5px; color: var(--fg3); }
  .mc-type { padding: 1px 8px; border-radius: 999px; background: var(--raise); color: var(--fg2); }
  .mc-open { text-align: left; background: none; border: 0; padding: 0; cursor: pointer; display: grid; gap: 2px; }
  .mc-open b { font-size: 14.5px; color: var(--fg); overflow-wrap: anywhere; }
  .mc-open small { font-size: 12px; color: var(--fg3); }
  .mc-acts { display: flex; align-items: center; justify-content: space-between; gap: 8px; margin-top: auto; padding-top: 4px; }
  .ib-cfg { display: grid; place-items: center; width: 30px; height: 30px; border-radius: 8px; border: 1px solid var(--line2); background: var(--raise); color: var(--fg2); cursor: pointer; }
  .ib-cfg:hover { border-color: var(--line3); color: var(--fg); }

  .empty { padding: 36px 20px; border-radius: 16px; border: 1px dashed var(--line2); text-align: center; display: grid; gap: 6px; color: var(--fg2); }
  .empty b { color: var(--fg); font-size: 15px; }
  .empty p { margin: 0; font-size: 13px; }
</style>
