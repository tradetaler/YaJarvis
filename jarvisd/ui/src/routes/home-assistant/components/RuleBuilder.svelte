<script>
  import { onMount } from "svelte";
  import { api, toast, upload } from "#helpers/core.js";
  import {
    ACTION_DEVICE_DOMAINS,
    TRIGGER_DEVICE_DOMAINS,
    WEEKDAY_LABELS,
    deviceActionsFor,
    domain,
    formatConditionRu,
    formatStepRu,
    formatTriggerRu,
    hasBrightness,
    iconOf,
    isService,
    parseDelaySeconds,
    secondsToHms,
    stateText,
    svg,
    triggerStatesFor,
  } from "./model.js";

  const TRIG_TYPES = [
    { id: "phrases", icon: "mic", title: "Я скажу фразу", hint: "Запуск сразу после «Джарвис, …»" },
    { id: "time", icon: "clock", title: "По времени", hint: "Каждый день или в нужные дни" },
    { id: "sun", icon: "sunrise", title: "Закат / рассвет", hint: "Автоматически по солнцу" },
    { id: "state", icon: "sensor", title: "Датчик / прибор", hint: "Дверь, движение, розетка…" },
    { id: "all_states", icon: "sensor", title: "Когда совпадут все состояния", hint: "Например, дверь закрыта и никого нет дома" },
  ];

  const SUN_OFFSETS = [
    ["", "Точно в момент"],
    ["-00:30:00", "За 30 мин до"],
    ["-00:15:00", "За 15 мин до"],
    ["00:15:00", "Через 15 мин после"],
    ["00:30:00", "Через 30 мин после"],
  ];

  const STATE_FOR_OPTS = [
    ["", "Сразу"],
    ["00:00:30", "30 секунд"],
    ["00:01:00", "1 минуту"],
    ["00:05:00", "5 минут"],
    ["00:15:00", "15 минут"],
  ];

  let {
    entities = [],
    areas = [],
    haRooms = [],
    initial = null,
    onclose = () => {},
    onsaved = () => {},
  } = $props();

  let seq = 1;
  const nextUid = () => `s_${seq++}`;

  let entityMap = $derived(new Map(entities.map((e) => [e.entity_id, e])));
  let hasSayScript = $derived(entities.some((e) => e.entity_id === "script.yajarvis_say"));

  function initState() {
    const t0 = initial?.triggers?.[0];
    const conds = initial?.conditions || [];
    const wk = conds.find((c) => c.kind === "weekdays");
    const tr = conds.find((c) => c.kind === "time_range");
    const deviceConditions = conds.filter((c) => c.kind === "state").map((c) => ({...c, uid: nextUid()}));

    let trigType = "phrases";
    let phrases = [];
    let trigTime = "08:00";
    let trigSun = "sunset";
    let trigSunOffset = "";
    let trigEntityId = "";
    let trigTo = "on";
    let trigFor = "";

    if (t0?.kind === "phrases") {
      trigType = "phrases";
      phrases = [...(t0.phrases || [])];
    } else if (t0?.kind === "time") {
      trigType = "time";
      trigTime = (t0.at || "08:00").slice(0, 5);
    } else if (t0?.kind === "sun") {
      trigType = "sun";
      trigSun = t0.event === "sunrise" ? "sunrise" : "sunset";
      trigSunOffset = t0.offset || "";
    } else if (t0?.kind === "state") {
      trigType = "state";
      trigEntityId = t0.entity_id || "";
      trigTo = t0.to || "";
      trigFor = t0.for || "";
    } else if (t0?.kind === "all_states") {
      trigType = "all_states";
    }

    const steps = (initial?.steps || []).map((st) => {
      if (st.kind === "sound") {
        return { uid: nextUid(), kind: "sound", sound: st.sound, volume: st.volume ?? 100, currentVolume: Boolean(st.use_current_volume) };
      }
      if (st.kind === "delay") {
        const secs = parseDelaySeconds(st.delay);
        if (secs >= 60 && secs % 60 === 0) {
          return { uid: nextUid(), kind: "delay", value: secs / 60, unit: "min" };
        }
        return { uid: nextUid(), kind: "delay", value: secs, unit: "sec" };
      }
      if (st.kind === "service" && (st.entity_id === "script.yajarvis_say" || st.service === "script.yajarvis_say")) {
        const vars = st.data?.variables || st.data || {};
        return {
          uid: nextUid(),
          kind: "say",
          phrase_id: String(vars.phrase_id || "").trim().toLowerCase(),
          text: String(vars.text || ""),
          profile_id: String(vars.profile || vars.profile_id || "").trim(),
          volume: Number(vars.manual_volume ?? vars.volume) || 6,
          currentVolume: vars.volume === 0,
          chime: Boolean(vars.chime),
          respect_night: vars.respect_night !== false,
        };
      }
      return {
        uid: nextUid(),
        kind: "service",
        service: st.service || "",
        entity_id: st.entity_id || "",
        data: st.data ? structuredClone(st.data) : null,
      };
    });

    return {
      id: initial?.id || "",
      mode: initial?.mode || "single",
      description: initial?.description || "",
      name: initial?.name || "",
      nameTouched: Boolean(initial?.id),
      trigType,
      phrases,
      trigTime,
      trigSun,
      trigSunOffset,
      trigEntityId,
      trigTo,
      trigFor,
      weekdays: [...(wk?.weekdays || [])],
      useTimeWindow: Boolean(tr),
      afterTime: (tr?.after || "08:00").slice(0, 5),
      beforeTime: (tr?.before || "23:00").slice(0, 5),
      deviceConditions,
      extraOpen: Boolean(tr || deviceConditions.length || (wk && trigType !== "time")),
      steps,
    };
  }

  const init = initState();

  let name = $state(init.name);
  let nameTouched = $state(init.nameTouched);
  let trigType = $state(init.trigType);
  let phrases = $state(init.phrases);
  let phraseDraft = $state("");

  let trigTime = $state(init.trigTime);
  let trigSun = $state(init.trigSun);
  let trigSunOffset = $state(init.trigSunOffset);
  let trigEntityId = $state(init.trigEntityId);
  let trigTo = $state(init.trigTo);
  let trigFor = $state(init.trigFor);

  let weekdays = $state(init.weekdays);
  let extraOpen = $state(init.extraOpen);
  let useTimeWindow = $state(init.useTimeWindow);
  let afterTime = $state(init.afterTime);
  let beforeTime = $state(init.beforeTime);
  let deviceConditions = $state(init.deviceConditions);
  let mode = $state(init.mode);
  let description = $state(init.description);

  function addCondition() {
    const device = triggerDevices.find(e => !deviceConditions.some(c => c.entity_id === e.entity_id));
    if (!device) return;
    deviceConditions = [...deviceConditions, {uid:nextUid(), kind:"state", entity_id:device.entity_id, state:triggerStatesFor(device)[0]?.[0] || device.state || "on"}];
  }

  function selectConditionDevice(condition, id) {
    const device = entityMap.get(id);
    condition.entity_id = id;
    condition.state = triggerStatesFor(device)[0]?.[0] || device?.state || "on";
  }

  let steps = $state(init.steps);

  let stepCounts = $derived.by(() => {
    const counts = new Map();
    for (const s of steps) {
      if (s.kind === "service" && s.entity_id) {
        counts.set(s.entity_id, (counts.get(s.entity_id) || 0) + 1);
      }
    }
    return counts;
  });

  // Встроенные пикеры для шагов
  let picker = $state(null); // null | "device" | "scene" | "room"
  let pickerQuery = $state("");
  let pickerRoom = $state("all");

  let busy = $state(false);
  let err = $state("");

  let voiceProfiles = $state.raw([]);
  let savedPhrases = $state.raw([]);
  let sayBusy = $state({});
  let sounds = $state([]);
  let soundBusy = $state(false);
  let soundError = $state("");
  let soundName = $state("");

  async function loadSounds() {
    try {
      sounds = (await api("GET", "/api/home-assistant/sounds")).sounds || [];
      soundError = "";
    } catch (e) { soundError = e.message; }
  }

  function addSoundStep() {
    steps = [...steps, {uid:nextUid(), kind:"sound", sound:sounds[0]?.id || "", volume:100, currentVolume:true}];
  }

  async function soundAction(action) {
    if (soundBusy) return;
    soundBusy = true;
    soundError = "";
    try { await action(); }
    catch (e) { soundError = e.message; }
    finally { soundBusy = false; }
  }

  function playSound(step) {
    return soundAction(() => api("POST", "/api/home-assistant/sounds/play", {sound:step.sound, volume:step.volume, use_current_volume:step.currentVolume}));
  }

  function uploadSound(event, step) {
    const input = event.currentTarget;
    const file = input.files?.[0];
    if (!file) return;
    input.value = "";
    return soundAction(async () => {
      const label = soundName.trim() || file.name.replace(/\.[^.]+$/, "");
      const saved = await upload("POST", "/api/home-assistant/sounds?name=" + encodeURIComponent(label), file);
      soundName = "";
      await loadSounds();
      step.sound = saved.id;
    });
  }

  onMount(() => { void loadSounds(); });

  let profileMap = $derived(new Map(voiceProfiles.map((p) => [p.id, p])));
  let activeProfile = $derived(voiceProfiles.find((p) => p.active) || null);

  function newPhraseId() {
    const rnd = typeof crypto !== "undefined" && crypto.getRandomValues
      ? [...crypto.getRandomValues(new Uint8Array(4))].map((b) => b.toString(16).padStart(2, "0")).join("")
      : Math.floor(Math.random() * 0xffffffff).toString(16).padStart(8, "0");
    return `sc_${rnd}`;
  }

  async function loadHaPhrases() {
    try {
      const data = await api("GET", "/api/ha/phrases");
      voiceProfiles = data.profiles || [];
      savedPhrases = data.phrases || [];
      let changed = false;
      const next = steps.map((st) => {
        if (st.kind !== "say") return st;
        const pid = (st.phrase_id || "").trim().toLowerCase();
        const txt = (st.text || "").trim();
        if (pid) {
          const matched = savedPhrases.find((p) => p.id === pid);
          if (matched && !st.profile_id && matched.profile_id) {
            changed = true;
            return { ...st, profile_id: matched.profile_id };
          }
          return st;
        }
        if (txt) {
          const matched = savedPhrases.find((p) => p.ready && p.text.trim() === txt)
            || savedPhrases.find((p) => p.text.trim() === txt);
          if (matched) {
            changed = true;
            return { ...st, phrase_id: matched.id, profile_id: st.profile_id || matched.profile_id || "" };
          }
        }
        return st;
      });
      if (changed) steps = next;
    } catch {
      // Игнорируем ошибку, если мост ещё не инициализирован
    }
  }

  onMount(() => {
    void loadHaPhrases();
  });

  function profileEngineLabel(p) {
    return p.mode === "classic" ? (p.tts_engine || "classic") : (p.engine || p.mode || "");
  }

  function cachedInfoForStep(st) {
    const txt = (st.text || "").trim();
    if (!txt) return null;
    const pid = (st.phrase_id || "").trim().toLowerCase();
    const profId = st.profile_id || "";
    if (pid) {
      const exact = savedPhrases.find(
        (ph) => ph.id === pid && ph.ready && ph.text.trim() === txt && (ph.profile_id || "") === profId,
      );
      if (exact) return exact;
    }
    return savedPhrases.find(
      (ph) => ph.ready && ph.text.trim() === txt && (ph.profile_id || "") === profId,
    ) || null;
  }

  let triggerDevices = $derived.by(() =>
    entities
      .filter((e) => TRIGGER_DEVICE_DOMAINS.has(domain(e)) && !isService(e))
      .sort((a, b) => (a.area || "я").localeCompare(b.area || "я", "ru") || a.name.localeCompare(b.name, "ru")),
  );

  let triggerEntity = $derived(entityMap.get(trigEntityId) || null);

  $effect(() => {
    if (trigType === "state" && !trigEntityId && triggerDevices.length > 0) {
      const first = triggerDevices[0];
      trigEntityId = first.entity_id;
      trigTo = triggerStatesFor(first)[0]?.[0] || "on";
    }
  });

  let triggerGroups = $derived.by(() => {
    const map = new Map();
    for (const e of triggerDevices) {
      const k = e.area || "Другое";
      if (!map.has(k)) map.set(k, []);
      map.get(k).push(e);
    }
    return [...map.entries()];
  });

  let actionDevices = $derived.by(() => {
    const q = pickerQuery.trim().toLowerCase();
    return entities
      .filter((e) => ACTION_DEVICE_DOMAINS.has(domain(e)) && !isService(e) && !e.sub)
      .filter((e) => pickerRoom === "all" || (pickerRoom === "__none__" ? !e.area : e.area === pickerRoom))
      .filter((e) => !q || e.name.toLowerCase().includes(q) || (e.area || "").toLowerCase().includes(q))
      .sort((a, b) => (a.area || "я").localeCompare(b.area || "я", "ru") || a.name.localeCompare(b.name, "ru"));
  });

  let sceneAndScripts = $derived.by(() => {
    const q = pickerQuery.trim().toLowerCase();
    return entities
      .filter((e) => (domain(e) === "scene" || domain(e) === "script") && e.entity_id !== "script.yajarvis_say")
      .filter((e) => !q || e.name.toLowerCase().includes(q))
      .sort((a, b) => a.name.localeCompare(b.name, "ru"));
  });

  let pickerRooms = $derived.by(() => {
    const set = new Set(areas.filter(Boolean));
    for (const e of entities) if (e.area && ACTION_DEVICE_DOMAINS.has(domain(e))) set.add(e.area);
    return [...set].sort((a, b) => a.localeCompare(b, "ru"));
  });

  let effectivePhrases = $derived.by(() => {
    const out = [...phrases];
    const draft = phraseDraft.trim();
    if (draft && out.length < 10 && !out.some((p) => p.toLowerCase() === draft.toLowerCase())) {
      out.push(draft);
    }
    return out;
  });

  let sunOffsetsList = $derived.by(() => {
    if (!trigSunOffset || SUN_OFFSETS.some(([v]) => v === trigSunOffset)) return SUN_OFFSETS;
    return [...SUN_OFFSETS, [trigSunOffset, trigSunOffset]];
  });

  let stateForList = $derived.by(() => {
    if (!trigFor || STATE_FOR_OPTS.some(([v]) => v === trigFor)) return STATE_FOR_OPTS;
    return [...STATE_FOR_OPTS, [trigFor, trigFor]];
  });

  let suggestedName = $derived.by(() => {
    if (trigType === "phrases") {
      const p = effectivePhrases[0];
      if (!p) return "";
      return p.charAt(0).toUpperCase() + p.slice(1);
    }
    if (trigType === "time") return trigTime ? `По времени в ${trigTime}` : "";
    if (trigType === "sun") return trigSun === "sunrise" ? "На рассвете" : "На закате";
    if (trigType === "state") {
      if (!triggerEntity) return "";
      const st = triggerStatesFor(triggerEntity).find(([v]) => v === trigTo)?.[1] || trigTo;
      return `${triggerEntity.name}: ${st.toLowerCase()}`;
    }
    return "";
  });

  $effect(() => {
    if (!nameTouched) name = suggestedName;
  });

  function addPhrase() {
    const p = phraseDraft.trim();
    if (!p) return;
    if (phrases.length >= 10) {
      toast("Максимум 10 фраз для одного сценария", true);
      return;
    }
    if (phrases.some((x) => x.toLowerCase() === p.toLowerCase())) {
      phraseDraft = "";
      return;
    }
    phrases = [...phrases, p];
    phraseDraft = "";
  }

  function removePhrase(idx) {
    phrases = phrases.filter((_, i) => i !== idx);
  }

  function toggleWeekday(day) {
    weekdays = weekdays.includes(day) ? weekdays.filter((d) => d !== day) : [...weekdays, day];
  }

  function addDeviceStep(e) {
    const acts = deviceActionsFor(e);
    const first = acts[0] || { service: `${domain(e)}.turn_on`, label: "Включить" };
    steps = [
      ...steps,
      {
        uid: nextUid(),
        kind: "service",
        service: first.service,
        entity_id: e.entity_id,
        data: null,
      },
    ];
    toast("Добавлено: " + e.name);
  }

  function addDelayStep() {
    steps = [...steps, { uid: nextUid(), kind: "delay", value: 5, unit: "sec" }];
  }

  function addSayStep() {
    steps = [
      ...steps,
      {
        uid: nextUid(),
        kind: "say",
        phrase_id: newPhraseId(),
        text: "",
        profile_id: "",
        volume: 6,
        currentVolume: true,
        chime: false,
        respect_night: true,
      },
    ];
  }

  function addRoomStep(r) {
    const d = (r.entity || "").split(".")[0];
    let step;
    if (d === "script") {
      const hasData = r.service_data && Object.keys(r.service_data).length > 0;
      step = {
        uid: nextUid(),
        kind: "service",
        service: "script.turn_on",
        entity_id: r.entity,
        data: hasData ? { variables: structuredClone(r.service_data) } : null,
      };
    } else if (d === "notify") {
      step = {
        uid: nextUid(),
        kind: "service",
        service: "notify.send_message",
        entity_id: r.entity,
        data: { message: `'${String(r.room_ids || "").replaceAll("'", "''")}'` },
      };
    } else {
      step = {
        uid: nextUid(),
        kind: "service",
        service: "text.set_value",
        entity_id: r.entity,
        data: { value: `'${String(r.room_ids || "").replaceAll("'", "''")}'` },
      };
    }
    steps = [...steps, step];
    toast(`Добавлена уборка: ${r.name}`);
  }

  function moveStep(idx, dir) {
    const next = idx + dir;
    if (next < 0 || next >= steps.length) return;
    const copy = [...steps];
    [copy[idx], copy[next]] = [copy[next], copy[idx]];
    steps = copy;
  }

  function removeStep(idx) {
    steps = steps.filter((_, i) => i !== idx);
  }

  function patchStep(idx, patch) {
    steps = steps.map((s, i) => (i === idx ? { ...s, ...patch } : s));
  }

  function patchStepByUid(uid, patch) {
    steps = steps.map((s) => (s.uid === uid ? { ...s, ...patch } : s));
  }

  async function upsertSayPhrase(step, { generate = false, force = false } = {}) {
    const text = (step.text || "").trim();
    const phraseId = (step.phrase_id || "").trim().toLowerCase() || newPhraseId();
    const scenarioLabel = (finalName || "Сценарий").slice(0, 24);
    const res = await api("POST", "/api/ha/phrases", {
      id: phraseId,
      name: `${scenarioLabel}: ${text.slice(0, 32)}`,
      text,
      profile_id: step.profile_id || "",
      volume: step.currentVolume ? 0 : Math.max(1, Math.min(10, Number(step.volume) || 6)),
      chime: Boolean(step.chime),
      respect_night: step.respect_night !== false,
      generate,
      force,
    });
    return { phraseId, res };
  }

  async function cacheSayStep(idx, force = false) {
    const st = steps[idx];
    if (!st || st.kind !== "say" || !(st.text || "").trim() || busy || sayBusy[st.uid]) return;
    sayBusy = { ...sayBusy, [st.uid]: "cache" };
    try {
      const { phraseId, res } = await upsertSayPhrase(st, { generate: true, force });
      patchStepByUid(st.uid, { phrase_id: phraseId });
      await loadHaPhrases();
      toast(res.cached ? "Фраза уже в кеше" : "Фраза записана в кеш — работает без интернета");
    } catch (e) {
      toast(e.message, true);
    } finally {
      const next = { ...sayBusy };
      delete next[st.uid];
      sayBusy = next;
    }
  }

  async function playSayStep(idx) {
    const st = steps[idx];
    if (!st || st.kind !== "say" || !(st.text || "").trim() || busy || sayBusy[st.uid]) return;
    sayBusy = { ...sayBusy, [st.uid]: "play" };
    try {
      const { phraseId } = await upsertSayPhrase(st, { generate: false });
      patchStepByUid(st.uid, { phrase_id: phraseId });
      const res = await api("POST", `/api/ha/phrases/${encodeURIComponent(phraseId)}/play`, {
        volume: st.currentVolume ? 0 : Math.max(1, Math.min(10, Number(st.volume) || 6)),
        respect_night: false,
        wait: true,
      });
      await loadHaPhrases();
      toast(res.cached ? "Воспроизведено из кеша" : "Фраза озвучена и сохранена в кеш");
    } catch (e) {
      toast(e.message, true);
    } finally {
      const next = { ...sayBusy };
      delete next[st.uid];
      sayBusy = next;
    }
  }

  function changeService(idx, newService) {
    const cur = steps[idx];
    if (!cur) return;
    let data = cur.data ? { ...cur.data } : null;
    if (newService === "climate.set_temperature") {
      data = { temperature: Number(data?.temperature) || 22 };
    } else if (newService === "climate.set_hvac_mode") {
      data = { hvac_mode: data?.hvac_mode || "cool" };
    } else if (newService === "cover.set_cover_position") {
      data = { position: Number(data?.position) || 50 };
    } else if (newService === "light.turn_on") {
      data = data?.brightness_pct != null ? { brightness_pct: data.brightness_pct } : null;
    } else {
      data = null;
    }
    patchStep(idx, { service: newService, data });
  }

  function toggleBrightness(idx, enabled) {
    const cur = steps[idx];
    if (!cur) return;
    patchStep(idx, { data: enabled ? { brightness_pct: Number(cur.data?.brightness_pct) || 80 } : null });
  }

  function previewTriggerObj() {
    if (trigType === "phrases") return { kind: "phrases", phrases: effectivePhrases };
    if (trigType === "time") return { kind: "time", at: trigTime || "08:00" };
    if (trigType === "all_states") return { kind: "all_states" };
    if (trigType === "sun") return { kind: "sun", event: trigSun, offset: trigSunOffset };
    return { kind: "state", entity_id: trigEntityId, to: trigTo, for: trigFor };
  }

  function previewStepObj(s) {
    if (s.kind === "delay") {
      return { kind: "delay", delay: secondsToHms(s.unit === "min" ? s.value * 60 : s.value) };
    }
    if (s.kind === "say") {
      const vars = { text: s.text, volume: s.volume };
      if (s.phrase_id) vars.phrase_id = s.phrase_id;
      if (s.profile_id) vars.profile = s.profile_id;
      return {
        kind: "service",
        service: "script.turn_on",
        entity_id: "script.yajarvis_say",
        data: { variables: vars },
      };
    }
    return s;
  }

  let canTrigger = $derived.by(() => {
    if (trigType === "phrases") return effectivePhrases.length > 0;
    if (trigType === "time") return Boolean(trigTime);
    if (trigType === "sun") return Boolean(trigSun);
    if (trigType === "state") return Boolean(trigEntityId);
    if (trigType === "all_states") return deviceConditions.length >= 2
      && new Set(deviceConditions.map(c => c.entity_id)).size === deviceConditions.length;
    return false;
  });

  let validSteps = $derived(
    steps.length > 0 && steps.every((s) => (s.kind === "say" ? Boolean(s.text.trim())
      : s.kind === "sound" ? Boolean(s.sound && sounds.some(cue => cue.id === s.sound)) : true)),
  );

  let finalName = $derived((name.trim() || suggestedName).trim());
  let canSave = $derived(Boolean(finalName) && canTrigger && validSteps && !busy
    && deviceConditions.every(c => c.entity_id && c.state.trim()));

  async function save(ev) {
    ev.preventDefault();
    if (!canSave) return;
    busy = true;
    err = "";
    try {
      const triggerPayload = (() => {
        if (trigType === "phrases") return [{ phrases: effectivePhrases }];
        if (trigType === "time") return [{ time: trigTime }];
        if (trigType === "all_states") return [];
        if (trigType === "sun") {
          return [trigSunOffset ? { sun: trigSun, offset: trigSunOffset } : { sun: trigSun }];
        }
        const t = { entity_id: trigEntityId };
        if (trigTo) t.to = trigTo;
        if (trigFor) t.for = trigFor;
        return [t];
      })();

      const condPayload = [];
      if (weekdays.length > 0 && weekdays.length < 7) {
        condPayload.push({ weekdays });
      }
      if (useTimeWindow && (afterTime || beforeTime)) {
        const w = {};
        if (afterTime) w.after = afterTime;
        if (beforeTime) w.before = beforeTime;
        condPayload.push(w);
      }
      condPayload.push(...deviceConditions.map(c => ({entity_id:c.entity_id, state:c.state.trim()})));

      let cacheWarn = "";
      let sayCount = 0;
      const preparedSteps = [];
      for (const s of steps) {
        if (s.kind !== "say") {
          preparedSteps.push(s);
          continue;
        }
        sayCount += 1;
        const phraseId = (s.phrase_id || "").trim().toLowerCase() || newPhraseId();
        if (phraseId !== s.phrase_id) {
          patchStepByUid(s.uid, { phrase_id: phraseId });
        }
        const normalized = { ...s, phrase_id: phraseId };
        preparedSteps.push(normalized);
        try {
          await upsertSayPhrase(normalized, { generate: true, force: false });
        } catch (e) {
          if (!cacheWarn) cacheWarn = e.message;
        }
      }

      const stepsPayload = preparedSteps.map((s) => {
        if (s.kind === "sound") return {sound:s.sound, volume:s.volume, use_current_volume:s.currentVolume};
        if (s.kind === "delay") {
          const secs = Math.max(1, Math.round((Number(s.value) || 1) * (s.unit === "min" ? 60 : 1)));
          return { delay: secondsToHms(secs) };
        }
        if (s.kind === "say") {
          const vars = {
            phrase_id: s.phrase_id,
            text: s.text.trim(),
            volume: s.currentVolume ? 0 : Math.max(1, Math.min(10, Number(s.volume) || 6)),
            ...(s.currentVolume ? { manual_volume: s.volume } : {}),
            cache: true,
            chime: Boolean(s.chime),
            respect_night: s.respect_night !== false,
          };
          if (s.profile_id) vars.profile = s.profile_id;
          return {
            service: "script.turn_on",
            entity_id: "script.yajarvis_say",
            data: { variables: vars },
          };
        }
        const item = { service: s.service };
        if (s.entity_id) item.entity_id = s.entity_id;
        if (s.data && Object.keys(s.data).length > 0) item.data = s.data;
        return item;
      });

      const body = {
        name: finalName,
        triggers: triggerPayload,
        conditions: condPayload,
        steps: stepsPayload,
      };
      if (init.id) body.id = init.id;
      body.description = description;
      body.mode = mode;
      if (trigType === "all_states") body.all_states = true;

      const res = await api("POST", "/api/home-assistant/automations", body);
      if (cacheWarn) {
        toast(`Сценарий сохранён, но кеш фразы не записался (${cacheWarn}) — запишите позже кнопкой «Закешировать»`, true);
      } else if (sayCount > 0) {
        toast(`Сценарий «${finalName}» сохранён, фразы в кеше`);
      } else {
        toast(res?.message || `Сценарий «${finalName}» сохранён`);
      }
      onsaved(res);
    } catch (e) {
      err = e.message;
      toast(e.message, true);
    } finally {
      busy = false;
    }
  }

  function hoverMarquee(node) {
    const stop = () => {
      for (const box of node.querySelectorAll(".pk-info > b, .pk-info > small")) {
        box.classList.remove("pk-mq");
        const track = box.querySelector(".pk-track");
        if (track) {
          track.style.removeProperty("--mq-shift");
          track.style.removeProperty("--mq-dur");
        }
      }
    };

    const start = () => {
      stop();
      for (const box of node.querySelectorAll(".pk-info > b, .pk-info > small")) {
        const track = box.querySelector(".pk-track");
        if (!track) continue;
        const overflow = Math.ceil(box.scrollWidth - box.clientWidth);
        if (overflow <= 2) continue;
        const shift = overflow + 8;
        const dur = Math.max(2.2, shift / 22);
        track.style.setProperty("--mq-shift", `-${shift}px`);
        track.style.setProperty("--mq-dur", `${dur.toFixed(2)}s`);
        box.classList.add("pk-mq");
      }
    };

    const onLeave = () => {
      if (!node.matches(":focus-visible")) stop();
    };
    const onBlur = () => {
      if (!node.matches(":hover")) stop();
    };

    node.addEventListener("pointerenter", start);
    node.addEventListener("pointerleave", onLeave);
    node.addEventListener("focusin", start);
    node.addEventListener("focusout", onBlur);

    return {
      destroy() {
        node.removeEventListener("pointerenter", start);
        node.removeEventListener("pointerleave", onLeave);
        node.removeEventListener("focusin", start);
        node.removeEventListener("focusout", onBlur);
      },
    };
  }
</script>

<form class="rule-builder card" onsubmit={save}>
  <header class="rule-builder-h">
    <div>
      <h2>{init.id ? "Редактировать сценарий" : "Новый сценарий «ЕСЛИ → ТО»"}</h2>
      <p>Выберите, когда сценарий должен запускаться и что сделать по порядку.</p>
    </div>
    <button type="button" class="btn ghost sm" onclick={onclose} aria-label="Закрыть конструктор">
      {@html svg("x", "ti")} Закрыть
    </button>
  </header>

  <!-- Блок 1: ЕСЛИ -->
  <section class="step-box">
    <div class="sb-head">
      <span class="badge-num">1</span>
      <div>
        <h3>ЕСЛИ — когда запускать?</h3>
        <small>Выберите одно событие, которое запустит сценарий</small>
      </div>
    </div>

    <div class="trig-cards" role="radiogroup" aria-label="Когда запускать">
      {#each TRIG_TYPES as tt (tt.id)}
        <button
          type="button"
          class="tcard"
          class:on={trigType === tt.id}
          role="radio"
          aria-checked={trigType === tt.id}
          onclick={() => { trigType = tt.id; }}
        >
          <span class="tc-ic">{@html svg(tt.icon)}</span>
          <span class="tc-txt">
            <b>{tt.title}</b>
            <small>{tt.hint}</small>
          </span>
        </button>
      {/each}
    </div>

    <div class="trig-cfg">
      {#if trigType === "phrases"}
        <div class="f">
          <label for="rb-phrase">Скажите «Джарвис, …» и одну из этих фраз</label>
          <div class="row nw">
            <input
              id="rb-phrase"
              type="text"
              maxlength="100"
              bind:value={phraseDraft}
              placeholder="Например: включи кино"
              onkeydown={(ev) => {
                if (ev.key === "Enter") {
                  ev.preventDefault();
                  addPhrase();
                }
              }}
            >
            <button type="button" class="btn" disabled={!phraseDraft.trim() || phrases.length >= 10} onclick={addPhrase}>
              {@html svg("plus", "ti")} Добавить
            </button>
          </div>
          <small class="hint">Можно добавить до 10 вариантов фразы (например: «я ушёл», «пока»). Если введёте одну фразу и сразу нажмёте «Сохранить», она добавится сама.</small>
        </div>

        {#if phrases.length > 0}
          <div class="ph-chips">
            {#each phrases as p, i (`${p}-${i}`)}
              <span class="ph-chip">
                «{p}»
                <button type="button" aria-label={"Убрать фразу " + p} onclick={() => removePhrase(i)}>
                  {@html svg("x", "ti")}
                </button>
              </span>
            {/each}
          </div>
        {/if}

      {:else if trigType === "time"}
        <div class="time-row">
          <div class="f">
            <label for="rb-time">Во сколько</label>
            <input id="rb-time" type="time" bind:value={trigTime}>
          </div>
          <div class="f grow">
            <span class="lbl">Дни недели (пусто — каждый день)</span>
            <div class="days">
              {#each WEEKDAY_LABELS as [id, label] (id)}
                <button type="button" class="day" class:on={weekdays.includes(id)} onclick={() => toggleWeekday(id)}>{label}</button>
              {/each}
              <button type="button" class="day-pre" onclick={() => weekdays = ["mon", "tue", "wed", "thu", "fri"]}>Будни</button>
              <button type="button" class="day-pre" onclick={() => weekdays = ["sat", "sun"]}>Выходные</button>
              {#if weekdays.length > 0}
                <button type="button" class="day-pre" onclick={() => weekdays = []}>Каждый день</button>
              {/if}
            </div>
          </div>
        </div>

      {:else if trigType === "sun"}
        <div class="row">
          <div class="seg" role="group" aria-label="Событие солнца">
            <button type="button" class:on={trigSun === "sunset"} onclick={() => trigSun = "sunset"}>На закате</button>
            <button type="button" class:on={trigSun === "sunrise"} onclick={() => trigSun = "sunrise"}>На рассвете</button>
          </div>
          <select aria-label="Смещение по времени" bind:value={trigSunOffset}>
            {#each sunOffsetsList as [val, label] (val)}
              <option value={val}>{label}</option>
            {/each}
          </select>
        </div>

      {:else if trigType === "state"}
        {#if triggerDevices.length === 0}
          <p class="hint">Подходящих датчиков или устройств не найдено.</p>
        {:else}
          <div class="state-grid">
            <div class="f">
              <label for="rb-trig-dev">Устройство или датчик</label>
              <select
                id="rb-trig-dev"
                value={trigEntityId}
                onchange={(ev) => {
                  const id = ev.currentTarget.value;
                  trigEntityId = id;
                  const ent = entityMap.get(id);
                  trigTo = triggerStatesFor(ent)[0]?.[0] || "on";
                }}
              >
                {#each triggerGroups as [roomName, list] (roomName)}
                  <optgroup label={roomName}>
                    {#each list as e (e.entity_id)}
                      <option value={e.entity_id}>{e.name}</option>
                    {/each}
                  </optgroup>
                {/each}
              </select>
            </div>
            <div class="f">
              <label for="rb-trig-st">Что произошло</label>
              <select id="rb-trig-st" bind:value={trigTo}>
                {#each triggerStatesFor(triggerEntity) as [val, label] (val)}
                  <option value={val}>{label}</option>
                {/each}
              </select>
            </div>
            <div class="f">
              <label for="rb-trig-for">Держится подряд</label>
              <select id="rb-trig-for" bind:value={trigFor}>
                {#each stateForList as [val, label] (val)}
                  <option value={val}>{label}</option>
                {/each}
              </select>
            </div>
          </div>
        {/if}
      {/if}
    </div>

    <div class="extra-wrap">
      <button type="button" class="link-btn" onclick={() => extraOpen = !extraOpen}>
        {extraOpen ? "Скрыть доп. ограничения" : "+ Только если… (необязательно: время, дни, датчик)"}
      </button>

      {#if extraOpen || trigType === "all_states"}
        <div class="extra-box">
          {#if trigType !== "time"}
            <div class="f">
              <span class="lbl">Только в дни недели (пусто — в любые)</span>
              <div class="days">
                {#each WEEKDAY_LABELS as [id, label] (id)}
                  <button type="button" class="day" class:on={weekdays.includes(id)} onclick={() => toggleWeekday(id)}>{label}</button>
                {/each}
              </div>
            </div>
          {/if}

          <div class="extra-row">
            <label class="sw">
              <input type="checkbox" bind:checked={useTimeWindow}>
              <span class="tr"></span>
              <span>Ограничить по времени суток</span>
            </label>
            {#if useTimeWindow}
              <div class="row">
                <label class="inline-time">с <input type="time" bind:value={afterTime}></label>
                <label class="inline-time">до <input type="time" bind:value={beforeTime}></label>
              </div>
            {/if}
          </div>

          <div class="extra-row">
            <span class="lbl">Все условия должны выполняться одновременно</span>
            {#each deviceConditions as condition, i (condition.uid)}
              <div class="row condition-row">
                <span class="note">{i === 0 ? "Если" : "И"}</span>
                <select aria-label={"Устройство условия " + (i + 1)} value={condition.entity_id}
                  onchange={event => selectConditionDevice(condition, event.currentTarget.value)}>
                  {#if !entityMap.has(condition.entity_id)}
                    <option value={condition.entity_id}>{condition.entity_id}</option>
                  {/if}
                  {#each triggerGroups as [roomName, list] (roomName)}
                    <optgroup label={roomName}>{#each list as e (e.entity_id)}
                      <option value={e.entity_id}>{e.name}</option>
                    {/each}</optgroup>
                  {/each}
                </select>
                <input aria-label={"Требуемое состояние " + (i + 1)} list={"rb-cond-values-" + condition.uid}
                  bind:value={condition.state} placeholder="Например, on или home" />
                <datalist id={"rb-cond-values-" + condition.uid}>
                  {#each triggerStatesFor(entityMap.get(condition.entity_id)) as [value, label]}
                    <option {value}>{label}</option>
                  {/each}
                </datalist>
                <button type="button" class="btn sm" onclick={() => deviceConditions = deviceConditions.filter(c => c.uid !== condition.uid)}>Убрать</button>
              </div>
            {/each}
            <button type="button" class="btn sm" disabled={deviceConditions.length >= 6 || triggerDevices.length <= deviceConditions.length} onclick={addCondition}>Добавить условие «И»</button>
            {#if trigType === "all_states" && deviceConditions.length < 2}
              <small>Выберите хотя бы два разных устройства. Сценарий запустится, когда последнее из них перейдёт в нужное состояние.</small>
            {/if}
          </div>
        </div>
      {/if}
    </div>
  </section>

  <details class="step-box">
    <summary>Описание и поведение при повторном запуске</summary>
    <div class="f">
      <label for="rb-description">Описание сценария</label>
      <textarea id="rb-description" maxlength="400" bind:value={description}></textarea>
    </div>
    <div class="f">
      <label for="rb-mode">Если сценарий ещё выполняется</label>
      <select id="rb-mode" bind:value={mode}>
        <option value="single">Пропустить новый запуск</option>
        <option value="restart">Перезапустить сначала</option>
        <option value="queued">Поставить новый запуск в очередь</option>
        <option value="parallel">Запустить параллельно</option>
      </select>
    </div>
  </details>

  <div class="flow-sep" aria-hidden="true">
    <span>{@html svg("arrowDown", "ti")} ТОГДА ВЫПОЛНИТЬ ПО ПОРЯДКУ</span>
  </div>

  <!-- Блок 2: ТО СДЕЛАТЬ -->
  <section class="step-box">
    <div class="sb-head">
      <span class="badge-num">2</span>
      <div>
        <h3>ТО — что сделать?</h3>
        <small>Добавьте одно или несколько действий. Можно ставить паузы между шагами.</small>
      </div>
    </div>

    {#if steps.length === 0}
      <div class="steps-empty">
        Пока не добавлено ни одного действия — выберите устройство или действие кнопками ниже.
      </div>
    {:else}
      <ol class="step-list">
        {#each steps as st, i (st.uid)}
          {@const ent = st.entity_id ? entityMap.get(st.entity_id) : null}
          <li class="step-card">
            <span class="step-idx">{i + 1}</span>

            <div class="step-body">
              {#if st.kind === "delay"}
                <div class="step-top">
                  <span class="st-ic">{@html svg("clock", "ti")}</span>
                  <b>Пауза перед следующим шагом</b>
                </div>
                <div class="row">
                  <input
                    type="number"
                    min="1"
                    max="1440"
                    class="num-sm"
                    aria-label="Длительность паузы"
                    value={st.value}
                    oninput={(ev) => patchStep(i, { value: Math.max(1, Number(ev.currentTarget.value) || 1) })}
                  >
                  <select
                    aria-label="Единицы паузы"
                    value={st.unit}
                    onchange={(ev) => patchStep(i, { unit: ev.currentTarget.value })}
                  >
                    <option value="sec">секунд</option>
                    <option value="min">минут</option>
                  </select>
                </div>

              {:else if st.kind === "sound"}
                <div class="say-box">
                  <strong>Звуковой сигнал колонки</strong>
                  <div class="say-controls">
                    <label class="say-prof">Сигнал
                      <select bind:value={st.sound}>
                        {#if !sounds.some(cue => cue.id === st.sound)}
                          <option value={st.sound}>{st.sound ? "Сигнал удалён" : "Выберите звук"}</option>
                        {/if}
                        {#each sounds as cue (cue.id)}<option value={cue.id}>{cue.name}</option>{/each}
                      </select>
                    </label>
                    <button class="btn sm" type="button" disabled={soundBusy || !st.sound} onclick={() => playSound(st)}>Прослушать</button>
                    {#if sounds.find(cue => cue.id === st.sound)?.custom}
                      <button class="btn sm" type="button" disabled={soundBusy}
                        onclick={() => {
                          if (confirm("Удалить этот звук с колонки? Сценарии, которые его используют, нужно обновить.")) {
                            void soundAction(async () => {
                              await api("DELETE", "/api/home-assistant/sounds/" + encodeURIComponent(st.sound));
                              st.sound = "";
                              await loadSounds();
                            });
                          }
                        }}>Удалить файл</button>
                    {/if}
                  </div>
                  <label class="sw">
                    <input type="checkbox" bind:checked={st.currentVolume}><span class="tr"></span>
                    Использовать текущую громкость колонки
                  </label>
                  {#if !st.currentVolume}
                    <label class="say-prof">Громкость сигнала · {st.volume}%
                      <input type="range" min="5" max="100" step="5" bind:value={st.volume}>
                    </label>
                  {/if}
                  <details>
                    <summary>Загрузить свой сигнал</summary>
                    <p class="note">Ogg Opus (.opus или .ogg), до 5 секунд и 128 КиБ.</p>
                    <label class="say-prof">Название <input type="text" maxlength="80" bind:value={soundName} placeholder="Имя из файла"></label>
                    <input type="file" aria-label="Загрузить звуковой сигнал" accept=".opus,.ogg,audio/ogg" disabled={soundBusy} onchange={event => uploadSound(event, st)}>
                  </details>
                  {#if soundError}<p class="note" role="alert">{soundError}</p>{/if}
                </div>
              {:else if st.kind === "say"}
                {@const cached = cachedInfoForStep(st)}
                <div class="step-top">
                  <span class="st-ic">{@html svg("speaker", "ti")}</span>
                  <b>Озвучить фразу колонкой</b>
                </div>
                <div class="say-box">
                  <input
                    type="text"
                    maxlength="300"
                    placeholder="Что сказать? Например: Приятного просмотра!"
                    value={st.text}
                    oninput={(ev) => patchStep(i, { text: ev.currentTarget.value })}
                  >
                  <div class="say-controls">
                    <label class="say-prof">
                      <span>Профиль озвучки</span>
                      <select
                        aria-label="Профиль озвучки фразы"
                        value={st.profile_id || ""}
                        onchange={(ev) => patchStep(i, { profile_id: ev.currentTarget.value })}
                      >
                        <option value="">
                          {activeProfile
                            ? `Активный профиль (${activeProfile.name})`
                            : "Активный профиль"}
                        </option>
                        {#if st.profile_id && !profileMap.has(st.profile_id)}
                          <option value={st.profile_id}>Сохранённый ({st.profile_id})</option>
                        {/if}
                        {#each voiceProfiles as prof (prof.id)}
                          <option value={prof.id}>{prof.name} ({profileEngineLabel(prof)})</option>
                        {/each}
                      </select>
                    </label>
                    <label class="sw">
                      <input type="checkbox" checked={st.currentVolume} onchange={event => patchStep(i, {currentVolume:event.currentTarget.checked})}>
                      <span class="tr"></span>Использовать текущую громкость колонки
                    </label>
                    {#if !st.currentVolume}
                    <label class="vol-pick">
                      <span>Громкость: <b>{st.volume}</b></span>
                      <input
                        type="range"
                        min="1"
                        max="10"
                        step="1"
                        value={st.volume}
                        oninput={(ev) => patchStep(i, { volume: Number(ev.currentTarget.value) })}
                      >
                    </label>
                    {/if}
                  </div>
                  <div class="say-opts">
                    <label class="chk-sm">
                      <input
                        type="checkbox"
                        checked={st.respect_night !== false}
                        onchange={(ev) => patchStep(i, { respect_night: ev.currentTarget.checked })}
                      >
                      <span>Тишина ночью</span>
                    </label>
                    <label class="chk-sm">
                      <input
                        type="checkbox"
                        checked={Boolean(st.chime)}
                        onchange={(ev) => patchStep(i, { chime: ev.currentTarget.checked })}
                      >
                      <span>Звуковой сигнал</span>
                    </label>
                  </div>
                  <div class="say-cache-bar">
                    <span class="say-cache" class:ok={Boolean(cached)}>
                      {#if cached}
                        В кеше · {(cached.duration_ms / 1000).toFixed(1)} с · офлайн ({cached.profile_name})
                      {:else}
                        Запишется в кеш при сохранении (для работы без интернета)
                      {/if}
                    </span>
                    <div class="say-cache-btns">
                      <button
                        type="button"
                        class="btn ghost sm"
                        disabled={!st.text.trim() || busy || Boolean(sayBusy[st.uid])}
                        onclick={() => cacheSayStep(i, Boolean(cached))}
                      >
                        {sayBusy[st.uid] === "cache" ? "Кеширую…" : cached ? "Перезаписать" : "Закешировать"}
                      </button>
                      <button
                        type="button"
                        class="btn ghost sm"
                        disabled={!st.text.trim() || busy || Boolean(sayBusy[st.uid])}
                        onclick={() => playSayStep(i)}
                      >
                        {sayBusy[st.uid] === "play" ? "Играю…" : "Прослушать"}
                      </button>
                    </div>
                  </div>
                </div>

              {:else}
                {@const acts = ent ? deviceActionsFor(ent) : deviceActionsFor((st.service || "").split(".")[0])}
                {@const hasCurrentAct = acts.some((a) => a.service === st.service)}
                {@const curAct = acts.find((a) => a.service === st.service)}
                {@const isBriLight = (ent ? domain(ent) : (st.service || "").split(".")[0]) === "light" && st.service === "light.turn_on" && (!ent || hasBrightness(ent))}
                <div class="step-top">
                  <span class="st-ic">{@html svg(ent ? iconOf(ent) : "bolt", "ti")}</span>
                  <div>
                    <b>{ent ? ent.name : st.service}</b>
                    {#if ent?.area}<small class="muted-area">{ent.area}</small>{/if}
                  </div>
                </div>

                <div class="step-ctl">
                  <select
                    aria-label={"Действие для " + (ent?.name || st.service)}
                    value={st.service}
                    onchange={(ev) => changeService(i, ev.currentTarget.value)}
                  >
                    {#if !hasCurrentAct}
                      <option value={st.service}>{st.service}</option>
                    {/if}
                    {#each acts as act (act.service)}
                      <option value={act.service}>{act.label}</option>
                    {/each}
                  </select>

                  {#if isBriLight}
                    <label class="chk-sm">
                      <input
                        type="checkbox"
                        checked={st.data?.brightness_pct != null}
                        onchange={(ev) => toggleBrightness(i, ev.currentTarget.checked)}
                      >
                      <span>Яркость</span>
                    </label>
                    {#if st.data?.brightness_pct != null}
                      <label class="bri-inline">
                        <input
                          type="range"
                          min="1"
                          max="100"
                          value={st.data.brightness_pct}
                          oninput={(ev) => patchStep(i, { data: { ...st.data, brightness_pct: Number(ev.currentTarget.value) } })}
                        >
                        <span>{st.data.brightness_pct}%</span>
                      </label>
                    {/if}
                  {/if}

                  {#if curAct?.needsTemp || st.service.endsWith(".set_temperature")}
                    <label class="temp-inline">
                      <input
                        type="number"
                        min="16"
                        max="35"
                        step="0.5"
                        class="num-sm"
                        value={st.data?.temperature ?? 22}
                        oninput={(ev) => patchStep(i, { data: { ...st.data, temperature: Number(ev.currentTarget.value) || 22 } })}
                      >
                      <span>°C</span>
                    </label>
                  {/if}

                  {#if curAct?.needsHvac || st.service === "climate.set_hvac_mode"}
                    <select
                      aria-label="Режим климата"
                      value={st.data?.hvac_mode || "cool"}
                      onchange={(ev) => patchStep(i, { data: { ...st.data, hvac_mode: ev.currentTarget.value } })}
                    >
                      <option value="cool">Охлаждение</option>
                      <option value="heat">Обогрев</option>
                      <option value="dry">Осушение</option>
                      <option value="fan_only">Вентиляция</option>
                      <option value="auto">Авто</option>
                      <option value="off">Выкл</option>
                    </select>
                  {/if}

                  {#if curAct?.needsPosition || st.service === "cover.set_cover_position"}
                    <label class="bri-inline">
                      <input
                        type="range"
                        min="0"
                        max="100"
                        value={st.data?.position ?? 50}
                        oninput={(ev) => patchStep(i, { data: { ...st.data, position: Number(ev.currentTarget.value) } })}
                      >
                      <span>{st.data?.position ?? 50}%</span>
                    </label>
                  {/if}

                  {#if st.data?.variables?.room_id != null}
                    <span class="tag-pill">комната #{st.data.variables.room_id}</span>
                  {:else if st.data?.message || st.data?.value}
                    <span class="tag-pill">зона {st.data.message || st.data.value}</span>
                  {/if}
                </div>
              {/if}
            </div>

            <div class="step-ops">
              <button type="button" class="op-btn" disabled={i === 0} title="Выше" aria-label="Поднять шаг" onclick={() => moveStep(i, -1)}>
                {@html svg("up", "ti")}
              </button>
              <button type="button" class="op-btn" disabled={i === steps.length - 1} title="Ниже" aria-label="Опустить шаг" onclick={() => moveStep(i, 1)}>
                {@html svg("down", "ti")}
              </button>
              <button type="button" class="op-btn bad" title="Удалить шаг" aria-label="Удалить шаг" onclick={() => removeStep(i)}>
                {@html svg("x", "ti")}
              </button>
            </div>
          </li>
        {/each}
      </ol>
    {/if}

    <div class="add-bar">
      <button
        type="button"
        class={picker === "device" ? "btn primary sm" : "btn sm"}
        onclick={() => { picker = picker === "device" ? null : "device"; pickerQuery = ""; }}
      >
        {@html svg("plus", "ti")} Устройство
      </button>
      {#if entities.some((e) => domain(e) === "scene" || (domain(e) === "script" && e.entity_id !== "script.yajarvis_say"))}
        <button
          type="button"
          class={picker === "scene" ? "btn primary sm" : "btn sm"}
          onclick={() => { picker = picker === "scene" ? null : "scene"; pickerQuery = ""; }}
        >
          {@html svg("bolt", "ti")} Сцена / скрипт
        </button>
      {/if}
      <button type="button" class="btn sm" onclick={addDelayStep}>
        {@html svg("clock", "ti")} Пауза
      </button>
      <button type="button" class="btn sm" onclick={addSoundStep}>
        {@html svg("speaker", "ti")} Подать сигнал
      </button>
      {#if hasSayScript}
        <button type="button" class="btn sm" onclick={addSayStep}>
          {@html svg("speaker", "ti")} Сказать колонкой
        </button>
      {/if}
      {#if haRooms.length > 0}
        <button
          type="button"
          class={picker === "room" ? "btn primary sm" : "btn sm"}
          onclick={() => { picker = picker === "room" ? null : "room"; }}
        >
          {@html svg("vacuum", "ti")} Убрать комнату
        </button>
      {/if}
    </div>

    {#if picker === "device"}
      <div class="picker">
        <div class="pk-head">
          <input type="text" bind:value={pickerQuery} placeholder="Поиск устройства или комнаты…" aria-label="Найти устройство для шага">
          <button type="button" class="btn ghost sm" onclick={() => picker = null}>Готово</button>
        </div>
        {#if pickerRooms.length > 0}
          <div class="pk-rooms">
            <button type="button" class="pchip" class:on={pickerRoom === "all"} onclick={() => pickerRoom = "all"}>Все</button>
            {#each pickerRooms as r (r)}
              <button type="button" class="pchip" class:on={pickerRoom === r} onclick={() => pickerRoom = r}>{r}</button>
            {/each}
          </div>
        {/if}
        {#if actionDevices.length === 0}
          <p class="hint">Ничего не найдено — попробуйте сбросить поиск или комнату.</p>
        {:else}
          <div class="pk-grid">
            {#each actionDevices as dev (dev.entity_id)}
              <button
                type="button"
                class="pk-item"
                title={dev.area ? `${dev.name} — ${dev.area}` : dev.name}
                use:hoverMarquee
                onclick={() => addDeviceStep(dev)}
              >
                <span class="pk-ic">{@html svg(iconOf(dev), "ti")}</span>
                <span class="pk-info">
                  <b><span class="pk-track">{dev.name}</span></b>
                  <small><span class="pk-track">{dev.area ? `${dev.area} · ` : ""}{stateText(dev)}</span></small>
                </span>
                {#if stepCounts.get(dev.entity_id)}
                  <span class="pk-cnt">×{stepCounts.get(dev.entity_id)}</span>
                {/if}
                <span class="pk-add">{@html svg("plus", "ti")}</span>
              </button>
            {/each}
          </div>
        {/if}
      </div>
    {:else if picker === "scene"}
      <div class="picker">
        <div class="pk-head">
          <input type="text" bind:value={pickerQuery} placeholder="Найти сцену или скрипт…">
          <button type="button" class="btn ghost sm" onclick={() => picker = null}>Готово</button>
        </div>
        <div class="pk-grid">
          {#each sceneAndScripts as sc (sc.entity_id)}
            <button
              type="button"
              class="pk-item"
              title={sc.name}
              use:hoverMarquee
              onclick={() => addDeviceStep(sc)}
            >
              <span class="pk-ic">{@html svg("bolt", "ti")}</span>
              <span class="pk-info">
                <b><span class="pk-track">{sc.name}</span></b>
                <small><span class="pk-track">{domain(sc) === "scene" ? "Сцена" : "Скрипт"}</span></small>
              </span>
              {#if stepCounts.get(sc.entity_id)}
                <span class="pk-cnt">×{stepCounts.get(sc.entity_id)}</span>
              {/if}
              <span class="pk-add">{@html svg("plus", "ti")}</span>
            </button>
          {/each}
        </div>
      </div>
    {:else if picker === "room"}
      <div class="picker">
        <div class="pk-head">
          <b>Выберите комнату для уборки пылесосом</b>
          <button type="button" class="btn ghost sm" onclick={() => picker = null}>Готово</button>
        </div>
        <div class="pk-rooms">
          {#each haRooms as r (`${r.name}-${r.entity}`)}
            <button type="button" class="btn sm" onclick={() => addRoomStep(r)}>
              {@html svg("vacuum", "ti")} Убрать: {r.name}
            </button>
          {/each}
        </div>
      </div>
    {/if}
  </section>

  <!-- Блок 3: Итог и сохранение -->
  <footer class="rule-builder-foot">
    <div class="summary-box">
      <b>Что получится:</b>
      <p>
        <span>Если: {canTrigger ? formatTriggerRu(previewTriggerObj(), entityMap) : "…"}</span>
        {#if weekdays.length > 0 && weekdays.length < 7 && trigType !== "time"}
          <span> ({formatConditionRu({ kind: "weekdays", weekdays }, entityMap)})</span>
        {/if}
        {#if useTimeWindow && (afterTime || beforeTime)}
          <span> ({formatConditionRu({ kind: "time_range", after: afterTime, before: beforeTime }, entityMap)})</span>
        {/if}
        {#each deviceConditions as c (c.uid)}
          <span> и {formatConditionRu(c, entityMap)}</span>
        {/each}
        <span> → То: {steps.length > 0 ? steps.map((s) => formatStepRu(previewStepObj(s), entityMap, profileMap)).join(" → ") : "добавьте шаги"}</span>
      </p>
    </div>

    <div class="save-row">
      <div class="f grow">
        <label for="rb-name">Название сценария</label>
        <input
          id="rb-name"
          type="text"
          maxlength="100"
          bind:value={name}
          placeholder={suggestedName || "Например: Вечерний свет"}
          oninput={() => { nameTouched = true; }}
        >
      </div>
      <div class="save-btns">
        <button type="button" class="btn ghost" onclick={onclose} disabled={busy}>Отмена</button>
        <button type="submit" class="btn primary" disabled={!canSave}>
          {busy ? "Сохраняю…" : init.id ? "Сохранить изменения" : "Сохранить сценарий"}
        </button>
      </div>
    </div>
    {#if err}<p class="err" role="alert">{err}</p>{/if}
  </footer>
</form>

<style>
  .rule-builder { width: 100%; min-width: 0; display: grid; gap: 18px; padding: 20px; border-radius: 18px; border-color: color-mix(in srgb, var(--acc) 35%, var(--line)); margin-bottom: 22px; }
  .rule-builder-h { display: flex; justify-content: space-between; align-items: flex-start; gap: 12px; flex-wrap: wrap; }
  .rule-builder-h h2 { margin: 0; font-size: 18px; line-height: 24px; font-weight: 600; }
  .rule-builder-h p { margin: 4px 0 0; color: var(--fg2); font-size: 13px; }
  .rule-builder :global(.ti) { width: 15px; height: 15px; flex: none; }
  .rule-builder :global(.i) { width: 16px; height: 16px; flex: none; }
  .rule-builder input[type="time"] { background: var(--card); border: 1px solid var(--line2); border-radius: 8px; padding: 0 10px; height: 36px; color: var(--fg); }

  .step-box { display: grid; gap: 14px; min-width: 0; padding: 16px; border-radius: 14px; background: var(--bg); border: 1px solid var(--line); }
  .sb-head { display: flex; align-items: center; gap: 12px; }
  .sb-head h3 { margin: 0; font-size: 15px; font-weight: 600; }
  .sb-head small { display: block; color: var(--fg3); font-size: 12px; }
  .badge-num { display: grid; place-items: center; flex: none; width: 28px; height: 28px; border-radius: 50%; background: var(--acc); color: var(--on-acc); font-weight: 700; font-size: 14px; }

  .trig-cards { display: grid; grid-template-columns: repeat(auto-fit, minmax(170px, 1fr)); gap: 8px; }
  .tcard { display: flex; align-items: flex-start; gap: 10px; min-width: 0; padding: 11px 12px; text-align: left; border-radius: 12px;
    border: 1px solid var(--line2); background: var(--card); color: var(--fg); cursor: pointer;
    transition: border-color .14s var(--ease), background-color .14s var(--ease); }
  .tcard:hover { border-color: var(--line3); }
  .tcard.on { border-color: var(--acc); background: var(--acc-soft); }
  .tc-ic { display: grid; place-items: center; width: 32px; height: 32px; border-radius: 9px; background: var(--raise); color: var(--fg2); flex: none; }
  .tcard.on .tc-ic { background: var(--acc); color: var(--on-acc); }
  .tc-ic :global(.i) { width: 17px; height: 17px; }
  .tc-txt { display: grid; gap: 2px; min-width: 0; }
  .tc-txt b { font-size: 13.5px; }
  .tc-txt small { font-size: 11.5px; color: var(--fg3); line-height: 15px; }
  .tcard.on .tc-txt small { color: var(--acc-ink); }

  .trig-cfg { display: grid; gap: 12px; min-width: 0; }
  .hint { margin: 0; font-size: 12px; color: var(--fg3); line-height: 1.45; }
  .lbl { display: block; font-size: 13px; color: var(--fg2); margin-bottom: 6px; }
  .ph-chips { display: flex; flex-wrap: wrap; gap: 6px; }
  .ph-chip { display: inline-flex; align-items: center; gap: 6px; padding: 5px 8px 5px 12px; border-radius: 999px;
    background: var(--acc-soft); color: var(--acc-ink); border: 1px solid color-mix(in srgb, var(--acc) 35%, transparent); font-size: 13px; }
  .ph-chip button { display: grid; place-items: center; width: 20px; height: 20px; padding: 0; border: 0; border-radius: 50%;
    background: none; color: inherit; cursor: pointer; }
  .ph-chip button:hover { background: rgb(255 255 255 / .12); }

  .time-row { display: flex; flex-wrap: wrap; gap: 14px; align-items: flex-start; }
  .days { display: flex; flex-wrap: wrap; gap: 6px; align-items: center; }
  .day { height: 32px; min-width: 36px; padding: 0 10px; border-radius: 8px; border: 1px solid var(--line2); background: var(--card); cursor: pointer; font-size: 13px; }
  .day.on { background: var(--acc); border-color: var(--acc); color: var(--on-acc); }
  .day-pre { height: 30px; padding: 0 10px; border-radius: 8px; border: 1px dashed var(--line2); background: none; color: var(--fg2); font-size: 12px; cursor: pointer; }
  .day-pre:hover { color: var(--fg); border-color: var(--line3); }

  .state-grid { display: grid; grid-template-columns: minmax(200px, 1.4fr) minmax(150px, 1fr) minmax(130px, .8fr); gap: 10px; }
  @media (max-width: 680px) { .state-grid { grid-template-columns: minmax(0, 1fr); } }

  .extra-wrap { display: grid; gap: 10px; padding-top: 4px; border-top: 1px dashed var(--line); }
  .link-btn { justify-self: start; padding: 0; border: 0; background: none; color: var(--acc-ink); font-size: 13px; cursor: pointer; }
  .link-btn:hover { text-decoration: underline; }
  .extra-box { display: grid; gap: 12px; min-width: 0; padding: 12px; border-radius: 10px; background: var(--card); border: 1px solid var(--line); }
  .extra-row { display: grid; gap: 8px; }
  .inline-time { display: inline-flex; align-items: center; gap: 6px; font-size: 13px; color: var(--fg2); }

  .flow-sep { display: flex; justify-content: center; margin: 0; }
  .flow-sep span { display: inline-flex; align-items: center; gap: 6px; padding: 4px 12px; border-radius: 999px;
    background: var(--raise); border: 1px solid var(--line2); color: var(--fg2); font-size: 11.5px; font-weight: 600; letter-spacing: .04em; }
  .flow-sep :global(.ti) { width: 13px; height: 13px; color: var(--acc); }

  .steps-empty { padding: 18px 14px; border-radius: 10px; border: 1px dashed var(--line2); text-align: center; color: var(--fg3); font-size: 13px; }
  .step-list { list-style: none; margin: 0; padding: 0; display: grid; gap: 8px; }
  .step-card { display: grid; grid-template-columns: 26px minmax(0, 1fr) auto; align-items: start; gap: 10px; padding: 12px;
    border-radius: 12px; background: var(--card); border: 1px solid var(--line2); }
  .step-idx { display: grid; place-items: center; width: 26px; height: 26px; border-radius: 8px; background: var(--raise); color: var(--fg2); font-size: 12px; font-weight: 700; margin-top: 2px; }
  .step-body { display: grid; gap: 8px; min-width: 0; }
  .step-top { display: flex; align-items: center; gap: 8px; }
  .step-top b { font-size: 14px; }
  .muted-area { margin-left: 6px; color: var(--fg3); font-size: 12px; }
  .st-ic { display: grid; place-items: center; color: var(--acc-ink); }
  .st-ic :global(.ti) { width: 16px; height: 16px; }
  .step-ctl { display: flex; flex-wrap: wrap; align-items: center; gap: 8px 12px; }
  .step-ctl select { width: auto; min-width: 150px; height: 32px; font-size: 13px; }
  .num-sm { width: 76px; height: 32px; }
  .chk-sm { display: inline-flex; align-items: center; gap: 6px; font-size: 13px; color: var(--fg2); cursor: pointer; }
  .chk-sm input { accent-color: var(--acc); }
  .bri-inline, .temp-inline { display: inline-flex; align-items: center; gap: 6px; font-size: 13px; color: var(--fg2); }
  .bri-inline input { width: 110px; accent-color: var(--acc); }
  .condition-row { display:grid; grid-template-columns:auto minmax(100px, 1fr) minmax(100px, .7fr) auto; gap:8px; align-items:center; }
  @media (max-width:640px) { .condition-row { grid-template-columns:auto 1fr; } }
  .say-box { display: grid; gap: 10px; }
  .say-controls { display: grid; grid-template-columns: minmax(0, 1fr) auto; gap: 10px 12px; align-items: end; }
  @media (max-width: 640px) { .say-controls { grid-template-columns: minmax(0, 1fr); } }
  .say-prof { display: grid; gap: 4px; font-size: 12px; color: var(--fg2); min-width: 0; }
  .say-prof select { height: 34px; font-size: 13px; min-width: 0; }
  .vol-pick { display: inline-flex; align-items: center; gap: 8px; height: 34px; font-size: 12.5px; color: var(--fg2); }
  .vol-pick input { width: 88px; accent-color: var(--acc); }
  .say-opts { display: flex; flex-wrap: wrap; gap: 8px 16px; }
  .say-cache-bar { display: flex; flex-wrap: wrap; align-items: center; justify-content: space-between; gap: 8px; padding-top: 8px; border-top: 1px dashed var(--line); }
  .say-cache { font-size: 12px; color: var(--fg3); }
  .say-cache.ok { color: var(--ok); }
  .say-cache-btns { display: flex; gap: 6px; flex-wrap: wrap; }
  .tag-pill { font-size: 12px; padding: 2px 8px; border-radius: 999px; background: var(--raise); color: var(--fg2); }

  .step-ops { display: flex; gap: 2px; }
  .op-btn { display: grid; place-items: center; width: 28px; height: 28px; padding: 0; border: 1px solid transparent; border-radius: 8px;
    background: none; color: var(--fg2); cursor: pointer; }
  .op-btn:hover:not(:disabled) { background: var(--raise); color: var(--fg); }
  .op-btn.bad:hover:not(:disabled) { background: var(--bad-soft); color: var(--bad); }
  .op-btn:disabled { opacity: .3; cursor: default; }

  .add-bar { display: flex; flex-wrap: wrap; gap: 8px; }

  .picker { display: grid; gap: 10px; min-width: 0; padding: 12px; border-radius: 12px; background: var(--card); border: 1px solid var(--line2); }
  .pk-head { display: flex; align-items: center; gap: 8px; justify-content: space-between; }
  .pk-head input { flex: 1; min-width: 0; height: 34px; }
  .pk-rooms { display: flex; flex-wrap: wrap; gap: 6px; }
  .pchip { height: 26px; padding: 0 10px; border-radius: 999px; border: 1px solid var(--line2); background: var(--raise); color: var(--fg2); font-size: 12px; cursor: pointer; }
  .pchip.on { background: var(--acc-soft); border-color: var(--acc); color: var(--acc-ink); }
  .pk-grid { display: grid; grid-template-columns: repeat(auto-fill, minmax(210px, 1fr)); gap: 6px; max-height: 250px; overflow-y: auto; padding-right: 2px; }
  .pk-item { display: flex; align-items: center; gap: 9px; padding: 8px 10px; border-radius: 10px; border: 1px solid var(--line); background: var(--bg);
    text-align: left; cursor: pointer; transition: border-color .14s var(--ease), background-color .14s var(--ease); }
  .pk-item:hover { border-color: var(--acc); background: var(--raise); }
  .pk-ic { display: grid; place-items: center; width: 28px; height: 28px; border-radius: 8px; background: var(--raise); color: var(--fg2); flex: none; }
  .pk-info { flex: 1; min-width: 0; display: grid; grid-template-columns: minmax(0, 1fr); }
  .pk-info b, .pk-info small { display: block; min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .pk-info b { font-size: 13px; }
  .pk-info small { font-size: 11.5px; color: var(--fg3); }
  .pk-track { display: inline; }
  .pk-info b:global(.pk-mq), .pk-info small:global(.pk-mq) { text-overflow: clip; }
  .pk-info b:global(.pk-mq) .pk-track, .pk-info small:global(.pk-mq) .pk-track {
    display: inline-block;
    will-change: transform;
    animation: pk-marquee var(--mq-dur, 4s) linear 0.12s infinite;
  }
  @keyframes pk-marquee {
    0% { transform: translateX(0); }
    44%, 58% { transform: translateX(var(--mq-shift, 0px)); }
    92%, 100% { transform: translateX(0); }
  }
  @media (prefers-reduced-motion: reduce) {
    .pk-info b:global(.pk-mq) .pk-track, .pk-info small:global(.pk-mq) .pk-track { animation: none; }
  }
  .pk-add { color: var(--acc-ink); flex: none; }
  .pk-cnt { font-size: 11px; font-weight: 600; padding: 1px 6px; border-radius: 999px; background: var(--acc-soft); color: var(--acc-ink); flex: none; }

  .rule-builder-foot { display: grid; gap: 14px; min-width: 0; padding-top: 6px; border-top: 1px solid var(--line); }
  .summary-box { padding: 12px 14px; border-radius: 12px; background: var(--raise); border: 1px solid var(--line2); display: grid; gap: 4px; }
  .summary-box b { font-size: 12px; color: var(--fg3); text-transform: uppercase; letter-spacing: .04em; }
  .summary-box p { margin: 0; font-size: 13.5px; color: var(--fg); line-height: 1.45; }
  .save-row { display: flex; flex-wrap: wrap; gap: 12px; align-items: flex-end; }
  .grow { flex: 1; min-width: 220px; }
  .save-btns { display: flex; gap: 8px; flex-wrap: wrap; }
</style>
