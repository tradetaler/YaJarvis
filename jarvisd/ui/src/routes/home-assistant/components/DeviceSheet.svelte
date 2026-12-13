<script>
  import { KINDS, KIND_LABEL, POWER, TYPED, catOf, details, domain, hasBrightness, iconOf, isOn, stateText, svg } from "./model.js";

  /** e — карточка из /panel; null закрывает окно. */
  /** siblings — другие сущности того же устройства HA, device — {name, model} для заголовка группы. */
  let { e, areas, haUrl, busy = false, siblings = [], device = null, onclose, onsave, onpress, onselect = () => {} } = $props();

  let dialog;
  let name = $state("");
  let shownId = "";

  $effect(() => {
    if (!dialog) return;
    if (e && !dialog.open) dialog.showModal();
    if (!e && dialog.open) dialog.close();
  });
  // Поле имени заполняем при открытии другой карточки, а не на каждом живом обновлении.
  $effect(() => {
    if (e && e.entity_id !== shownId) {
      shownId = e.entity_id;
      name = e.custom_name || "";
    }
    if (!e) shownId = "";
  });

  let d = $derived(e ? domain(e) : "");
  let on = $derived(e ? isOn(e) : false);
  let typed = $derived(TYPED.includes(d));
  let bright = $state(0);
  $effect(() => { if (e) bright = e.attributes?.brightness != null ? Math.round(e.attributes.brightness / 2.55) : 100; });
  let target = $derived(e?.attributes?.temperature);

  function saveName() {
    const v = name.trim();
    if (v === (e.custom_name || "")) return;
    onsave({ name: v });
  }
</script>

<dialog bind:this={dialog} class="sheet" aria-labelledby="dev-title" onclose={onclose}
  onclick={(ev) => { if (ev.target === dialog) dialog.close(); }}>
  {#if e}
    <div class="inner">
      <header>
        <span class="bubble" class:on data-cat={catOf(e)}>{@html svg(iconOf(e))}</span>
        <div class="ttl">
          <h2 id="dev-title">{e.name}</h2>
          <p>{stateText(e)}{#if details(e)} · {details(e)}{/if}{#if e.area} · {e.area}{/if}</p>
        </div>
        <button type="button" class="btn ghost close" aria-label="Закрыть" onclick={() => dialog.close()}>{@html svg("x")}</button>
      </header>

      {#if e.state !== "unavailable"}
        <section class="ctl">
          {#if POWER.includes(d)}
            <button type="button" class="power" class:on disabled={busy} onclick={() => onpress(on ? "turn_off" : "turn_on")}>
              {@html svg("bolt")}<span>{on ? "Выключить" : "Включить"}</span>
            </button>
          {/if}
          {#if hasBrightness(e)}
            <label class="range">
              <span>Яркость <b>{bright}%</b></span>
              <input type="range" min="1" max="100" bind:value={bright} disabled={busy}
                onchange={() => onpress("turn_on", { brightness_pct: bright })}>
            </label>
          {/if}
          {#if (d === "climate" || d === "water_heater") && target != null}
            <div class="temp">
              <span>Поддерживать</span>
              <button type="button" class="btn" disabled={busy} aria-label="Холоднее" onclick={() => onpress("set_temperature", { temperature: target - 0.5 })}>−</button>
              <b>{target}°</b>
              <button type="button" class="btn" disabled={busy} aria-label="Теплее" onclick={() => onpress("set_temperature", { temperature: target + 0.5 })}>+</button>
            </div>
          {/if}
          {#if d === "cover"}
            <div class="row">
              <button type="button" class="btn" disabled={busy} onclick={() => onpress("open_cover")}>Открыть</button>
              <button type="button" class="btn" disabled={busy} onclick={() => onpress("stop_cover")}>Стоп</button>
              <button type="button" class="btn" disabled={busy} onclick={() => onpress("close_cover")}>Закрыть</button>
            </div>
          {:else if d === "vacuum"}
            <div class="row">
              <button type="button" class="btn" disabled={busy} onclick={() => onpress("start")}>Убирать</button>
              <button type="button" class="btn" disabled={busy} onclick={() => onpress("pause")}>Пауза</button>
              <button type="button" class="btn" disabled={busy} onclick={() => onpress("return_to_base")}>На базу</button>
              <button type="button" class="btn ghost" disabled={busy} onclick={() => onpress("locate")}>Где ты?</button>
            </div>
          {:else if d === "lock"}
            <button type="button" class="btn" disabled={busy} onclick={() => onpress(e.state === "locked" ? "unlock" : "lock")}>{e.state === "locked" ? "Отпереть" : "Запереть"}</button>
          {:else if d === "button" || d === "input_button"}
            <button type="button" class="btn" disabled={busy} onclick={() => onpress("press")}>Нажать</button>
          {:else if d === "scene" || d === "script"}
            <button type="button" class="btn" disabled={busy} onclick={() => onpress("turn_on")}>Запустить</button>
          {:else if d === "automation"}
            <button type="button" class="power" class:on disabled={busy} onclick={() => onpress(on ? "turn_off" : "turn_on")}>
              {@html svg("bolt")}<span>{on ? "Выключить" : "Включить"}</span>
            </button>
            <button type="button" class="btn" disabled={busy} onclick={() => onpress("trigger")}>Запустить сейчас</button>
          {/if}
        </section>
      {/if}

      <section class="cfg">
        <h3>Как это понимает Джарвис</h3>

        <label class="sw vis">
          <input type="checkbox" checked={!e.excluded} onchange={(ev) => onsave({ hidden: !ev.currentTarget.checked })}>
          <span class="tr"></span>
          <span><b>{e.excluded ? "Джарвис не видит это устройство" : "Джарвис видит и управляет голосом"}</b>
            <small>Скрытое не попадёт ни в «включи свет», ни в ответы модели</small></span>
        </label>

        <div class="f">
          <label for="dev-name">Как называть голосом</label>
          <div class="with-btn">
            <input id="dev-name" type="text" maxlength="60" bind:value={name} placeholder={e.ha_name}
              onkeydown={(ev) => { if (ev.key === "Enter") saveName(); }} onblur={saveName}>
            {#if e.custom_name}<button type="button" class="btn ghost sm" onclick={() => { name = ""; onsave({ name: "" }); }}>Как в HA</button>{/if}
          </div>
          <small class="hint">Например: «Джарвис, включи {name.trim() || e.name}». В Home Assistant: «{e.ha_name}».</small>
        </div>

        <div class="f">
          <label for="dev-room">Комната</label>
          <select id="dev-room" value={e.room || ""} onchange={(ev) => onsave({ room: ev.currentTarget.value })}>
            <option value="">{e.ha_area ? `Как в HA: ${e.ha_area}` : "Как в HA: без комнаты"}</option>
            {#each areas as a (a)}<option value={a}>{a}</option>{/each}
          </select>
        </div>

        {#if typed}
          <div class="f">
            <span class="lbl">Тип</span>
            <div class="kinds" role="radiogroup" aria-label="Тип устройства">
              <button type="button" role="radio" aria-checked={!e.kind} class:on={!e.kind} onclick={() => onsave({ kind: "" })}>
                <b>Авто</b><small>сейчас: {KIND_LABEL[e.auto_kind] || "не свет"}</small>
              </button>
              {#each KINDS as [id, label, hint] (id)}
                <button type="button" role="radio" aria-checked={e.kind === id} class:on={e.kind === id} onclick={() => onsave({ kind: id })}>
                  <b>{label}</b><small>{hint}</small>
                </button>
              {/each}
            </div>
          </div>
        {/if}
      </section>

      {#if siblings.length}
        <section class="sib">
          <h3>Ещё в этом устройстве{#if device?.name} · {device.name}{/if}</h3>
          {#if device?.model}<small class="hint">{device.model}</small>{/if}
          <div class="sib-list">
            {#each siblings as x (x.entity_id)}
              {@const xk = kindOf(x)}
              <button type="button" class="sib-row" class:muted={x.excluded} onclick={() => onselect(x.entity_id)}>
                <span class="sib-ic">{@html svg(iconOf(x))}</span>
                <span class="sib-n">{x.name}</span>
                {#if TYPED.includes(domain(x))}
                  <span class="sib-kind" class:main={xk === "main_light"} class:light={xk === "light"}>{KIND_LABEL[xk] || "Не свет"}</span>
                {/if}
                <span class="sib-s">{stateText(x)}</span>
              </button>
            {/each}
          </div>
        </section>
      {/if}

      <footer>
        <code>{e.entity_id}</code>
        {#if haUrl}<a href={`${haUrl}/history?entity_id=${encodeURIComponent(e.entity_id)}`} target="_blank" rel="noopener">{@html svg("ext", "ti")}Открыть в Home Assistant</a>{/if}
      </footer>
    </div>
  {/if}
</dialog>

<style>
  .sheet { box-sizing: border-box; margin: 0 0 0 auto; height: 100dvh; max-height: 100dvh; width: min(440px, 100vw); max-width: 100vw; padding: 0;
    border: 0; border-left: 1px solid var(--line2); background: var(--bg); color: var(--fg); }
  .sheet[open] { animation: slide .26s var(--ease); }
  .sheet::backdrop { background: rgb(5 5 8 / .6); backdrop-filter: blur(2px); }
  @keyframes slide { from { transform: translateX(40px); opacity: 0; } }
  .inner { display: flex; flex-direction: column; gap: 24px; padding: 20px 20px 28px; min-height: 100%; box-sizing: border-box; }
  header { display: flex; gap: 14px; align-items: center; }
  .ttl { flex: 1; min-width: 0; }
  h2 { margin: 0; font-size: 20px; line-height: 26px; overflow-wrap: anywhere; }
  .ttl p { margin: 2px 0 0; color: var(--fg2); font-size: 13px; }
  .close { width: 36px; padding: 0; flex: none; }
  .close :global(.i) { width: 18px; height: 18px; }
  .bubble { display: grid; place-items: center; flex: none; width: 52px; height: 52px; border-radius: 16px; background: var(--raise); color: var(--fg2); }
  .bubble :global(.i) { width: 26px; height: 26px; }
  .bubble.on { background: var(--acc); color: var(--on-acc); }
  .bubble.on[data-cat="light"] { background: #ffc46b; color: #3a2400; box-shadow: 0 0 22px #ffc46b55; }
  .bubble.on[data-cat="climate"] { background: #6bc3ff; color: #062236; }
  .ctl { display: grid; gap: 14px; padding: 16px; border-radius: 16px; background: var(--card); border: 1px solid var(--line); }
  .ctl:empty { display: none; }
  .power { display: flex; align-items: center; justify-content: center; gap: 10px; height: 52px; border-radius: 14px; border: 1px solid var(--line2);
    background: var(--raise); color: var(--fg); font: inherit; font-weight: 600; cursor: pointer; transition: background-color .16s var(--ease); }
  .power :global(.i) { width: 20px; height: 20px; }
  .power.on { background: var(--acc); border-color: var(--acc); color: var(--on-acc); }
  .power:disabled { opacity: .6; }
  .range { display: grid; gap: 8px; font-size: 13px; color: var(--fg2); }
  .range input { accent-color: var(--acc); }
  .temp { display: flex; align-items: center; gap: 10px; color: var(--fg2); font-size: 13px; }
  .temp span { flex: 1; }
  .temp b { min-width: 56px; text-align: center; font-size: 20px; color: var(--fg); }
  .temp .btn { width: 40px; padding: 0; font-size: 18px; }
  .row { display: flex; flex-wrap: wrap; gap: 8px; }
  .cfg { display: grid; gap: 18px; }
  h3 { margin: 0; font-size: 13px; font-weight: 600; color: var(--fg2); }
  .vis { align-items: flex-start; padding: 14px; border-radius: 14px; background: var(--card); border: 1px solid var(--line); }
  .vis > span:last-child { display: grid; gap: 2px; }
  .vis small, .hint { color: var(--fg3); font-size: 12px; }
  .with-btn { display: flex; gap: 8px; align-items: center; }
  .with-btn input { flex: 1; min-width: 0; }
  .kinds { display: grid; gap: 6px; }
  .kinds button { display: grid; gap: 2px; text-align: left; padding: 10px 12px; border-radius: 12px; border: 1px solid var(--line2); background: var(--card);
    color: var(--fg); font: inherit; cursor: pointer; transition: border-color .14s var(--ease), background-color .14s var(--ease); }
  .kinds button:hover { border-color: var(--line3); }
  .kinds button small { color: var(--fg3); font-size: 12px; }
  .kinds button.on { border-color: var(--acc); background: var(--acc-soft); }
  .kinds button.on small { color: var(--acc-ink); }
  .sib { display: grid; gap: 8px; }
  .sib-list { display: grid; gap: 4px; }
  .sib-row { display: flex; align-items: center; gap: 10px; padding: 8px 10px; border-radius: 10px;
    border: 1px solid var(--line); background: var(--card); color: var(--fg); font: inherit; font-size: 13px; text-align: left; cursor: pointer; }
  .sib-row:hover { border-color: var(--line3); }
  .sib-row.muted { opacity: .6; }
  .sib-ic { display: grid; place-items: center; color: var(--fg3); flex: none; }
  .sib-ic :global(.i) { width: 18px; height: 18px; }
  .sib-n { flex: 1; min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .sib-kind { font-size: 11px; padding: 1px 7px; border-radius: 999px; background: var(--raise); color: var(--fg3); white-space: nowrap; }
  .sib-kind.main { background: var(--acc-soft); color: var(--acc-ink); }
  .sib-kind.light { color: var(--fg2); }
  .sib-s { color: var(--fg3); font-size: 12px; white-space: nowrap; }
  footer { margin-top: auto; display: grid; gap: 8px; font-size: 12px; color: var(--fg3); }
  footer code { overflow-wrap: anywhere; }
  footer a { display: inline-flex; align-items: center; gap: 6px; color: var(--fg2); }
  footer :global(.ti) { width: 14px; height: 14px; }
  @media (prefers-reduced-motion: reduce) { .sheet[open] { animation: none; } }
</style>
