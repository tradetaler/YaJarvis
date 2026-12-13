<script>
  import { onMount, untrack } from "svelte";
  import { act, api, toast } from "#helpers/core.js";
  import { S } from "#state/panelState.js";

  /** embedded — настройки внутри страницы «Умный дом»; иначе карточка в «Подключениях» ведёт на страницу. */
  let { state: snapshot, refresh, embedded = false, initialSection = "", onsaved = () => {} } = $props();
  let current = $derived(snapshot.home_assistant || {});
  let address = $state(untrack(() => current.url || ""));
  let token = $state("");
  let insecureTls = $state(untrack(() => Boolean(current.insecure_tls)));
  let rooms = $state(untrack(() => copyRooms(current.rooms)));
  let aliases = $state(untrack(() => copyAliases(current.aliases)));
  let entities = $state.raw([]);
  let section = $state(untrack(() => initialSection || "Подключение"));
  $effect(() => {
    if (initialSection) section = initialSection;
  });
  let error = $state("");
  let defaultVacuum = $state(untrack(() => current.default_vacuum || ""));
  let requestId = 0;
  let sections = ["Подключение", "Активаторы", "Уборка", "Голос", "Мост", "Фразы"];
  let triggers = $state.raw([]);
  let vosk = $state.raw(null);
  let triggersErr = $state("");
  let triggersLoading = $state(false);

  async function loadTriggers() {
    triggersLoading = true;
    triggersErr = "";
    void api("GET", "/api/home-assistant/vosk")
      .then(data => { vosk = data.vosk || null; })
      .catch(() => {});
    try {
      const data = await api("GET", "/api/home-assistant/phrases");
      triggers = data.scenarios || [];
    } catch (e) {
      triggersErr = e.message;
    } finally {
      triggersLoading = false;
    }
  }

  const ADDON_LINK = "https://my.home-assistant.io/redirect/supervisor_add_addon_repository/?repository_url=https%3A%2F%2Fgithub.com%2Fnewfpv%2FYaJarvis";
  const DOCKER_CMD = "docker build -t jarvis-vosk https://github.com/newfpv/YaJarvis.git#main:jarvis-vosk && docker run -d --name jarvis-vosk --restart unless-stopped -p 2700:2700 jarvis-vosk";

  function installVosk(event) {
    return act(event.currentTarget, async () => {
      await api("POST", "/api/plugins/install", { id: "vosk" });
      await refresh();
      await loadTriggers();
    }, "Плагин «Быстрые фразы» установлен");
  }

  function discoverVosk(event) {
    return act(event.currentTarget, async () => {
      vosk = (await api("POST", "/api/home-assistant/vosk/discover", {})).vosk || null;
      if (!vosk?.ok) throw new Error(vosk?.error || "Vosk-сервер не найден");
    }, "Vosk-сервер найден");
  }

  function copyDocker() {
    navigator.clipboard?.writeText(DOCKER_CMD);
    toast("Команда скопирована");
  }
  let phrases = $state([]);
  let phraseProfiles = $state([]);
  let defaultPhraseVol = $state(6);
  let phrasesErr = $state("");
  let phraseBusy = $state({});

  onMount(() => {
    if (embedded) {
      void loadPhrases();
      if (current.configured) void loadTriggers();
      if (current.configured) {
        void reload();
        void loadInfo();
      }
    }
  });

  async function reload() {
    const id = ++requestId;
    error = "";
    try {
      const data = await api("GET", "/api/home-assistant/panel");
      if (id === requestId) entities = data.entities || [];
    } catch (e) {
      if (id === requestId) error = e.message;
    }
  }
  let info = $state.raw(null);
  let revealedBridgeToken = $state("");

  function copyRooms(list) {
    return (list || []).map((room) => ({
      ...room,
      service_data_text: room.service_data ? JSON.stringify(room.service_data) : "",
    }));
  }

  function copyAliases(list) {
    return (list || []).map((item) => ({ name: item.name || "", entity_id: item.entity_id || "", area: item.area || "" }));
  }

  function options(value, pattern) {
    const entries = new Map();
    if (value) entries.set(value, { entity_id: value });
    for (const entity of entities) {
      if (pattern.test(entity.entity_id)) entries.set(entity.entity_id, entity);
    }
    return [...entries.values()];
  }

  function addRoom() { rooms.push({ name: "", vacuum: "", entity: "", room_ids: "", service_data_text: "" }); }
  function removeRoom(index) { rooms.splice(index, 1); }

  function addAlias() { aliases.push({ name: "", entity_id: "", area: "" }); }
  function removeAlias(index) { aliases.splice(index, 1); }

  async function loadInfo() {
    if (!current.configured) {
      info = null;
      return;
    }
    try {
      info = await api("GET", "/api/home-assistant/info");
    } catch {
      info = null;
    }
  }

  async function loadPhrases() {
    phrasesErr = "";
    try {
      const data = await api("GET", "/api/ha/phrases");
      defaultPhraseVol = data.default_volume || 6;
      phraseProfiles = data.profiles || [];
      phrases = (data.phrases || []).map((p) => ({
        ...p,
        volume: p.volume || defaultPhraseVol,
        currentVolume: p.volume === 0,
        profile_id: p.profile_id || "",
        chime: Boolean(p.chime),
        respect_night: p.respect_night !== false,
      }));
    } catch (e) {
      phrasesErr = e.message;
    }
  }

  function addPhrase() {
    const used = new Set(phrases.map((p) => (p.id || "").trim().toLowerCase()));
    let num = 1;
    while (used.has(`phrase_${num}`)) num += 1;
    phrases.push({
      id: `phrase_${num}`,
      name: "",
      text: "",
      profile_id: "",
      volume: defaultPhraseVol,
      currentVolume: true,
      chime: false,
      respect_night: true,
      ready: false,
      duration_ms: 0,
      size_bytes: 0,
      isNew: true,
    });
  }

  async function savePhrase(index, generate = false, force = false) {
    const ph = phrases[index];
    if (!ph) return;
    phraseBusy = { ...phraseBusy, [index]: generate ? "gen" : "save" };
    phrasesErr = "";
    try {
      const res = await api("POST", "/api/ha/phrases", {
        id: ph.id,
        name: ph.name,
        text: ph.text,
        profile_id: ph.profile_id,
        volume: ph.currentVolume ? 0 : Number(ph.volume) || defaultPhraseVol,
        chime: Boolean(ph.chime),
        respect_night: Boolean(ph.respect_night),
        generate,
        force,
      });
      await loadPhrases();
      toast(
        generate
          ? res.cached
            ? "Фраза взята из кеша и сохранена"
            : "Фраза сгенерирована и сохранена"
          : "Фраза сохранена",
      );
    } catch (e) {
      phrasesErr = e.message;
      toast(e.message, true);
    } finally {
      const next = { ...phraseBusy };
      delete next[index];
      phraseBusy = next;
    }
  }

  async function generatePhrase(index, force = false) {
    await savePhrase(index, true, force);
  }

  async function playPhrase(index) {
    const ph = phrases[index];
    if (!ph || ph.isNew) return;
    phraseBusy = { ...phraseBusy, [index]: "play" };
    phrasesErr = "";
    try {
      const res = await api("POST", `/api/ha/phrases/${encodeURIComponent(ph.id)}/play`, {
        volume: ph.currentVolume ? 0 : Number(ph.volume) || defaultPhraseVol,
        respect_night: false,
        wait: true,
      });
      toast(res.cached ? "Воспроизведено из кеша" : "Фраза произнесена и сохранена");
      await loadPhrases();
    } catch (e) {
      phrasesErr = e.message;
      toast(e.message, true);
    } finally {
      const next = { ...phraseBusy };
      delete next[index];
      phraseBusy = next;
    }
  }

  async function removePhrase(index) {
    const ph = phrases[index];
    if (!ph) return;
    if (ph.isNew) {
      phrases.splice(index, 1);
      return;
    }
    phraseBusy = { ...phraseBusy, [index]: "del" };
    phrasesErr = "";
    try {
      await api("DELETE", `/api/ha/phrases/${encodeURIComponent(ph.id)}`);
      await loadPhrases();
      toast("Фраза удалена");
    } catch (e) {
      phrasesErr = e.message;
      toast(e.message, true);
    } finally {
      const next = { ...phraseBusy };
      delete next[index];
      phraseBusy = next;
    }
  }

  function discover(event) {
    return act(event.currentTarget, async () => {
      const data = await api("POST", "/api/home-assistant/rooms/discover", {});
      if (!data.rooms?.length) {
        toast("Автоматическое определение комнат недоступно. Можно выбрать готовые сценарии уборки.", true);
        return;
      }
      await reload();
      rooms = copyRooms(data.rooms);
      toast(`Найдено комнат: ${data.rooms.length}. Нажмите «Сохранить настройки уборки».`);
    });
  }

  let saveMessage = $state("");
  function payload() {
      const bindings = [];
      for (const room of rooms) {
        let parsedData = null;
        const rawData = (room.service_data_text || "").trim();
        if (rawData) {
          try {
            parsedData = JSON.parse(rawData);
          } catch {
            throw new Error(`Неверный JSON параметров для комнаты «${room.name || "?"}»`);
          }
        }
        bindings.push({
          name: (room.name || "").trim(),
          aliases: room.aliases || [],
          vacuum: room.vacuum || "",
          entity: room.entity || "",
          room_ids: (room.room_ids || "").trim(),
          info_entity: room.info_entity || "",
          info_room: room.info_room || "",
          result_entity: room.result_entity || "",
          ...(parsedData ? { service_data: parsedData } : {}),
        });
      }
      const cleanAliases = aliases
        .map((a) => ({ name: (a.name || "").trim(), entity_id: (a.entity_id || "").trim(), area: (a.area || "").trim() }))
        .filter((a) => a.name || a.entity_id);
      return {
        url: address,
        token,
        insecure_tls: Boolean(insecureTls),
        rooms: bindings,
        aliases: cleanAliases,
        default_vacuum: defaultVacuum,
      };
  }

  async function save(event) {
    const button = event.currentTarget;
    button.disabled = true;
    saveMessage = "";
    try {
      await api("PUT", "/api/home-assistant", payload());
      token = "";
      await refresh();
      rooms = copyRooms(S.home_assistant?.rooms);
      aliases = copyAliases(S.home_assistant?.aliases);
      await Promise.all([loadInfo(), reload()]);
      saveMessage = "Настройки сохранены.";
      onsaved();
    } catch (e) {
      saveMessage = e.message;
    } finally { button.disabled = false; }
  }

  function rotateBridgeToken(event) {
    return act(event.currentTarget, async () => {
      const data = await api("POST", "/api/home-assistant/bridge-token", {});
      revealedBridgeToken = data.token || "";
      await refresh();
    }, "Токен моста создан");
  }

  function deleteBridgeToken(event) {
    return act(event.currentTarget, async () => {
      await api("DELETE", "/api/home-assistant/bridge-token");
      revealedBridgeToken = "";
      await refresh();
    }, "Токен моста удалён");
  }

  function copyBridgeToken(event) {
    if (!revealedBridgeToken) return;
    navigator.clipboard?.writeText(revealedBridgeToken);
    toast("Токен скопирован");
  }

  export function disconnect(event) {
    return act(event.currentTarget, async () => {
      await api("DELETE", "/api/home-assistant");
      ++requestId;
      entities = [];
      defaultVacuum = "";
      rooms = [];
      aliases = [];
      info = null;
      await refresh();
    }, "Home Assistant отключён");
  }
</script>

{#if !embedded}
<div class="row"><a class="btn primary" href="/home-assistant">{current.configured ? "Открыть «Умный дом»" : "Подключить Home Assistant"}</a></div>
{:else}
<div class="ha-settings">
  <div class="seg" role="group" aria-label="Разделы настроек">{#each sections as tab}
    <button type="button" class:on={section === tab} aria-pressed={section === tab} onclick={() => { section = tab; saveMessage = ""; }}>{tab}</button>
  {/each}</div>
  <div class="ha-body">
  {#if saveMessage}<p role="status">{saveMessage}</p>{/if}
  {#if error}<p class="ha-error" role="alert">{error} <button class="btn" onclick={reload}>Повторить</button></p>{/if}
  {#if section === "Подключение"}
{#if current.configured && info}
  <div class={["vpn", info.ws_connected ? "ok" : "bad"]}>
    <b>{info.ws_connected ? "WebSocket подключён" : "REST-режим"}</b>
    <small>Устройств: {info.entities || 0} · Комнат: {info.areas || 0} · Скриптов: {info.scripts || 0}</small>
  </div>
{/if}

<div class="f"><label for="ha-url">Адрес сервера</label><input id="ha-url" type="url" bind:value={address} placeholder="http://192.168.1.10:8123"></div>
<div class="f"><label for="ha-token">Долгосрочный токен из профиля Home Assistant</label>
  <input id="ha-token" type="password" autocomplete="off" bind:value={token} placeholder={current.configured ? "Оставьте пустым, чтобы сохранить текущий" : "Вставьте токен"}>
</div>
<div class="f">
  <label class="sw">
    <input id="ha-insecure-tls" type="checkbox" bind:checked={insecureTls}>
    <span class="tr"></span>Принимать самоподписанный HTTPS-сертификат
  </label>
</div>
<div class="row">
  <button type="button" class="btn primary" id="ha-save" onclick={save}>Проверить и сохранить</button>
  {#if current.configured}
    <a href={current.url + "/config/integrations/dashboard"} target="_blank" rel="noopener">Открыть Home Assistant</a>
  {/if}
</div>

{:else if section === "Уборка"}
<div class="f"><label for="ha-default-vacuum">Какой пылесос отвечает на «выключи пылесос»</label>
<select id="ha-default-vacuum" bind:value={defaultVacuum}><option value="">Автовыбор по команде и состоянию уборки</option>
  {#each options(defaultVacuum, /^vacuum\./) as e (e.entity_id)}<option value={e.entity_id}>{e.attributes?.friendly_name || e.entity_id}</option>{/each}
</select></div>
<h3>Уборка по комнатам</h3><p class="note">Выберите готовый сценарий уборки либо действие Xiaomi с номерами зон. Без соответствия Джарвис попросит настроить комнату.</p>
<div id="ha-rooms">
  {#each rooms as room, index (room)}
    <div class="card" data-ha-room>
      <div class="f"><label for={"ha-name-" + index}>Название комнаты</label><input id={"ha-name-" + index} class="ha-name" bind:value={room.name} placeholder="Кухня"></div>
      <div class="f"><label for={"ha-vacuum-" + index}>Пылесос</label><select id={"ha-vacuum-" + index} class="ha-vacuum" bind:value={room.vacuum}>
        <option value="">Выберите…</option>
        {#each options(room.vacuum, /^vacuum\./) as entity (entity.entity_id)}
          <option value={entity.entity_id}>{entity.attributes?.friendly_name || entity.entity_id}</option>
        {/each}
      </select></div>
      <div class="f"><label for={"ha-entity-" + index}>Сценарий или действие уборки этой комнаты</label><select id={"ha-entity-" + index} class="ha-entity" bind:value={room.entity}>
        <option value="">Выберите…</option>
        {#each options(room.entity, /^(script|notify|text)\./) as entity (entity.entity_id)}
          <option value={entity.entity_id}>{entity.attributes?.friendly_name || entity.entity_id}</option>
        {/each}
      </select></div>
      <div class="f"><label for={"ha-ids-" + index}>Номера зон на карте — только для действия Xiaomi</label><input id={"ha-ids-" + index} class="ha-ids" bind:value={room.room_ids} placeholder="Например, 3 или 3,9"></div>
      <div class="f"><label for={"ha-data-" + index}>JSON-параметры скрипта (необязательно)</label><input id={"ha-data-" + index} class="code" bind:value={room.service_data_text} placeholder={'{"room_id": 6}'}></div>
      <button type="button" class="btn ghost" data-ha-remove onclick={() => removeRoom(index)}>Убрать комнату</button>
    </div>
  {/each}
</div>
<div class="row">
  <button type="button" class="btn" id="ha-discover-rooms" onclick={discover}>Найти комнаты пылесоса</button>
  <button type="button" class="btn" id="ha-add-room" onclick={addRoom}>Добавить комнату</button>
</div>

<button type="button" class="btn primary" onclick={save}>Сохранить настройки уборки</button>
{:else if section === "Голос"}
<h3>Голосовые псевдонимы</h3><p class="note">Быстрые имена для устройств или скриптов без задержки на нейросеть (например: «гостевой вайфай» → switch.guest_wifi).</p>
<div id="ha-aliases">
  {#each aliases as alias, index (alias)}
    <div class="card" data-ha-alias>
      <div class="f"><label for={"ha-alias-name-" + index}>Как сказать голосом</label><input id={"ha-alias-name-" + index} bind:value={alias.name} placeholder="гостевой вайфай"></div>
      <div class="f"><label for={"ha-alias-entity-" + index}>Сущность Home Assistant</label><input id={"ha-alias-entity-" + index} class="code" bind:value={alias.entity_id} list="ha-entity-datalist" placeholder="switch.guest_wifi"></div>
      <div class="f"><label for={"ha-alias-area-" + index}>Комната (необязательно)</label><input id={"ha-alias-area-" + index} bind:value={alias.area} placeholder="Зал"></div>
      <button type="button" class="btn ghost" onclick={() => removeAlias(index)}>Убрать</button>
    </div>
  {/each}
</div>
<datalist id="ha-entity-datalist">
  {#each entities as entity (entity.entity_id)}
    <option value={entity.entity_id}>{entity.attributes?.friendly_name || entity.entity_id}</option>
  {/each}
</datalist>
<div class="row">
  <button type="button" class="btn" id="ha-add-alias" onclick={addAlias}>Добавить псевдоним</button>
</div>

<button type="button" class="btn primary" onclick={save}>Сохранить псевдонимы</button>
{:else if section === "Мост"}
<h3>Обратная связь (Home Assistant → Джарвис)</h3>
<p class="note">Позволяет Home Assistant озвучивать уведомления через колонку, задавать вопросы ИИ, читать статус, менять громкость колонки и голоса, подсветку и музыку по API (<code>/api/ha/announce</code>, <code>/api/ha/status</code>, <code>/api/ha/action</code>). <a href="https://github.com/newfpv/YaJarvis/blob/main/docs/HOME-ASSISTANT.md" target="_blank" rel="noopener">Готовый YAML для Home Assistant</a>.</p>
<div class="card">
  <p class="note">Bearer-токен моста: <b>{current.bridge_token_set ? current.bridge_token_tail : "не создан"}</b></p>
  {#if revealedBridgeToken}
    <div class="f">
      <label for="ha-bridge-token">Новый токен (сохраните в secrets.yaml — показывается один раз)</label>
      <input id="ha-bridge-token" class="code" readonly value={revealedBridgeToken}>
    </div>
    <p class="note">Пример вызова в <code>rest_command</code>: <code>http://{typeof window !== "undefined" ? window.location.host : "192.168.x.x:8080"}/api/ha/announce</code></p>
    <div class="row">
      <button type="button" class="btn" onclick={copyBridgeToken}>Скопировать токен</button>
    </div>
  {/if}
  <div class="row">
    <button type="button" class="btn" id="ha-bridge-rotate" onclick={rotateBridgeToken}>{current.bridge_token_set ? "Перевыпустить токен" : "Создать токен"}</button>
    {#if current.bridge_token_set}
      <button type="button" class="btn ghost danger" id="ha-bridge-clear" onclick={deleteBridgeToken}>Удалить токен</button>
    {/if}
  </div>
</div>
  {:else if section === "Активаторы"}
<h3>Фразы-активаторы</h3>
<p class="note">«Джарвис, включи пылесос» — и сценарий Home Assistant запускается сразу, не дожидаясь ответа ИИ. Фразы берутся из автоматизаций с триггером «Предложение» (до 10 вариантов на сценарий). Их 10 секунд после слова «Джарвис» слушает Vosk у вас дома.</p>

<ol class="steps">
  <li class:done={vosk?.installed}>
    <div class="st-h"><b>1. Плагин «Быстрые фразы»</b>{#if vosk?.installed}<span class="ok-tag">установлен</span>{/if}</div>
    {#if vosk && !vosk.installed}
      <p class="note">Отдельный плагин: без него Джарвис фразы не слушает.</p>
      <div class="row"><button type="button" class="btn primary" onclick={installVosk}>Установить</button></div>
    {/if}
  </li>
  <li class:done={vosk?.ok}>
    <div class="st-h"><b>2. Vosk-сервер в домашней сети</b>{#if vosk?.ok}<span class="ok-tag">на связи · {vosk.url}</span>{/if}</div>
    {#if vosk?.installed && !vosk.ok}
      <p class="note">Колонке Vosk не по силам (мало памяти), поэтому он работает на компьютере с Home Assistant или любом другом дома. Джарвис найдёт его сам.{#if vosk.error} <span class="ha-error">{vosk.error}</span>{/if}</p>
      <div class="opt">
        <b>Home Assistant OS</b>
        <span class="note">Добавьте репозиторий, установите «Jarvis Vosk» и нажмите «Запустить».</span>
        <div class="row"><a class="btn" href={ADDON_LINK} target="_blank" rel="noopener">Добавить в Home Assistant</a></div>
      </div>
      <div class="opt">
        <b>Docker</b>
        <span class="note">Одна команда на компьютере с Docker:</span>
        <code class="cmd">{DOCKER_CMD}</code>
        <div class="row"><button type="button" class="btn ghost sm" onclick={copyDocker}>Скопировать</button></div>
      </div>
      <div class="row"><button type="button" class="btn primary" onclick={discoverVosk}>Найти сервер</button></div>
      <p class="note">Не находится? Укажите адрес вручную в «Подключения» → «Плагины» → «Быстрые фразы».</p>
    {/if}
  </li>
  <li class:done={triggers.length > 0}>
    <div class="st-h"><b>3. Фразы в сценариях</b>{#if triggers.length}<span class="ok-tag">{triggers.reduce((n, t) => n + t.phrases.length, 0)} фраз</span>{/if}</div>
    {#if triggersErr}<p class="ha-error" role="alert">{triggersErr}</p>{/if}
    {#if triggers.length}
      <div class="trig-list">
        {#each triggers as t (t.entity_id)}
          <div class="card trig">
            <b>{t.name}</b>
            <div class="trig-ph">{#each t.phrases as p (p)}<span>«{p}»</span>{/each}</div>
          </div>
        {/each}
      </div>
    {:else if !triggersLoading}
      <p class="note">Скажите Джарвису: «создай сценарий: когда скажу „включи пылесос“ или „начни уборку“, запусти пылесос», или добавьте в автоматизацию Home Assistant триггер «Предложение».</p>
    {/if}
    <div class="row"><button type="button" class="btn ghost sm" disabled={triggersLoading} onclick={loadTriggers}>{triggersLoading ? "Проверяю…" : "Обновить"}</button></div>
  </li>
</ol>
  {:else if section === "Фразы"}
<h3>Заготовленные фразы</h3>
<p class="note">Запишите фразу заранее выбранным ассистентом (например, ElevenLabs) — при срабатывании в Home Assistant она воспроизведётся мгновенно из кеша без ожидания и траты токенов. По умолчанию громкость {defaultPhraseVol} из 10.</p>
{#if phrasesErr}<p class="ha-phrase-err" role="alert">{phrasesErr}</p>{/if}
<div id="ha-phrases">
  {#each phrases as phrase, index (phrase)}
    <div class="card" data-ha-phrase>
      <div class="row">
        <div class="f ha-grow">
          <label for={"ha-ph-text-" + index}>Текст фразы</label>
          <input id={"ha-ph-text-" + index} type="text" bind:value={phrase.text} placeholder="Кто тут?">
        </div>
        <div class="f">
          <label for={"ha-ph-id-" + index}>ID для Home Assistant</label>
          <input id={"ha-ph-id-" + index} type="text" class="code" bind:value={phrase.id} readonly={!phrase.isNew} placeholder="door_who_is_there">
        </div>
      </div>
      <div class="row">
        <div class="f ha-grow">
          <label for={"ha-ph-name-" + index}>Название (необязательно)</label>
          <input id={"ha-ph-name-" + index} type="text" bind:value={phrase.name} placeholder="Дверь: Кто тут?">
        </div>
        <div class="f ha-grow">
          <label for={"ha-ph-prof-" + index}>Ассистент (из «Мозга»)</label>
          <select id={"ha-ph-prof-" + index} bind:value={phrase.profile_id}>
            <option value="">Активный ассистент</option>
            {#each phraseProfiles as prof (prof.id)}
              <option value={prof.id}>{prof.name} ({prof.tts_engine || prof.engine || prof.mode})</option>
            {/each}
          </select>
        </div>
      </div>
      <div class="f">
        <label class="sw">
          <input type="checkbox" bind:checked={phrase.currentVolume}><span class="tr"></span>
          Использовать текущую громкость колонки
        </label>
        {#if !phrase.currentVolume}
          <label for={"ha-ph-vol-" + index}>Громкость фразы · <b>{phrase.volume} / 10</b></label>
          <input id={"ha-ph-vol-" + index} type="range" min="1" max="10" step="1" bind:value={phrase.volume}>
        {/if}
      </div>
      <div class="row">
        <label class="sw">
          <input type="checkbox" bind:checked={phrase.chime}>
          <span class="tr"></span>Звуковой сигнал
        </label>
        <label class="sw">
          <input type="checkbox" bind:checked={phrase.respect_night}>
          <span class="tr"></span>Тишина ночью
        </label>
      </div>
      <p class="note">
        {#if phrase.ready}
          Записана · {(phrase.duration_ms / 1000).toFixed(1)} с (в кеше, {phrase.profile_name})
        {:else}
          Ещё не записана — нажмите «Записать» или озвучится и сохранится при первом вызове
        {/if}
      </p>
      <div class="row">
        <button type="button" class="btn primary" disabled={Boolean(phraseBusy[index])} onclick={() => savePhrase(index, false)}>Сохранить</button>
        <button type="button" class="btn" disabled={Boolean(phraseBusy[index])} onclick={() => generatePhrase(index, Boolean(phrase.ready))}>
          {phrase.ready ? "Перезаписать" : "Записать"}
        </button>
        {#if !phrase.isNew}
          <button type="button" class="btn" disabled={Boolean(phraseBusy[index])} onclick={() => playPhrase(index)}>Прослушать</button>
        {/if}
        <button type="button" class="btn ghost danger" disabled={Boolean(phraseBusy[index])} onclick={() => removePhrase(index)}>Удалить</button>
      </div>
      <p class="note">Вызов из HA: <code>{`{"phrase_id": "${phrase.id}"}`}</code></p>
    </div>
  {/each}
</div>
<div class="row">
  <button type="button" class="btn" id="ha-add-phrase" onclick={addPhrase}>Добавить фразу</button>
</div>
  {/if}
  </div>
  {#if current.configured}
    <div class="row danger-zone"><button type="button" class="btn ghost danger" onclick={disconnect}>Отключить Home Assistant</button></div>
  {/if}
</div>
{/if}

<style>
  .ha-settings { display:grid; gap:20px; max-width:760px; }
  .ha-body { display:grid; gap:16px; align-content:start; }
  .ha-error { color:var(--bad); }
  .ha-grow { flex:1; min-width:180px; }
  .ha-phrase-err { color:var(--bad); }
  .steps { list-style: none; margin: 0; padding: 0; display: grid; gap: 12px; }
  .steps > li { display: grid; gap: 10px; padding: 16px; border-radius: 14px; border: 1px solid var(--line); background: var(--card); }
  .steps > li.done { border-color: color-mix(in srgb, var(--ok) 40%, var(--line)); }
  .st-h { display: flex; flex-wrap: wrap; align-items: center; gap: 8px; }
  .ok-tag { font-size: 12px; padding: 1px 8px; border-radius: 999px; background: var(--ok-soft); color: var(--ok); overflow-wrap: anywhere; }
  .opt { display: grid; gap: 6px; padding: 12px; border-radius: 12px; background: var(--raise); }
  .cmd { display: block; font: 12px/18px var(--mono); padding: 8px 10px; border-radius: 8px; background: var(--bg0); overflow-wrap: anywhere; user-select: all; }
  .trig-list { display: grid; gap: 8px; }
  .trig { display: grid; gap: 8px; padding: 14px 16px; }
  .trig-ph { display: flex; flex-wrap: wrap; gap: 6px; }
  .trig-ph span { font-size: 13px; padding: 2px 10px; border-radius: 999px; background: var(--raise); color: var(--fg2); }
  .danger-zone { padding-top:16px; border-top:1px solid var(--line); }
</style>
