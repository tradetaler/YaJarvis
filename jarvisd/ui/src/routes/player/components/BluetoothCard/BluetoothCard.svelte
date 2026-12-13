<script>
  // Колонка как обычная Bluetooth-колонка: телефон или компьютер играет через неё любой звук.
  import { onMount } from "svelte";
  import { api, icon, toast } from "#helpers/core.js";
  import styles from "./BluetoothCard.module.css";

  let bt = $state.raw(null);
  let busy = $state(false);
  let failed = $state(false);
  let name = $state("");
  let nameTouched = false;
  let current = $derived(bt?.name || bt?.alias || "");
  let connected = $derived(bt?.connected || []);
  let headline = $derived(
    !bt ? (failed ? "Не удалось узнать состояние" : "Проверяю…")
      : !bt.supported ? "На этой колонке Bluetooth недоступен"
      : connected.length ? `Подключено: ${connected.join(", ")}`
      : bt.discoverable ? `Ждёт подключения: ищите «${bt.alias || "колонку"}» в настройках Bluetooth`
      : bt.powered ? "Включён, сейчас ничего не подключено"
      : "Выключен",
  );

  async function refresh() {
    try {
      bt = await api("GET", "/api/bluetooth");
      failed = false;
      if (!nameTouched) name = bt.name || bt.alias || "";
    } catch {
      failed = true;
    }
  }

  async function act(action, extra = {}) {
    if (busy) return;
    busy = true;
    try {
      const reply = await api("POST", "/api/bluetooth", { action, ...extra });
      if (action === "name") {
        nameTouched = false;
        bt = { ...bt, name: extra.name };
      }
      if (reply.status) bt = reply.status;
      toast(reply.message || "Готово");
    } catch (error) {
      toast(error.message, true);
    } finally {
      busy = false;
    }
  }

  function rename(event) {
    event.preventDefault();
    const value = name.trim();
    if (value && value !== current) void act("name", { name: value });
  }

  onMount(() => {
    void refresh();
    // Пока колонка ждёт телефон, проверяем чаще, чтобы сразу показать подключение.
    let timer = 0;
    const loop = () => {
      timer = setTimeout(async () => {
        if (!document.hidden) await refresh();
        loop();
      }, bt?.discoverable ? 3000 : 10000);
    };
    loop();
    return () => clearTimeout(timer);
  });
</script>

<section class={["card", styles.card]} aria-labelledby="bt-title">
  <div class={styles.head}>
    <span class={styles.badge} class:on={!!(bt?.powered && (bt.discoverable || connected.length))}>{@html icon("bluetooth")}</span>
    <div class={styles.text}>
      <h2 id="bt-title">Колонка по Bluetooth</h2>
      <p class="note">Подключите телефон или компьютер, и звук любого видео пойдёт на колонку. Голосом: «Джарвис, включи блютуз».</p>
    </div>
  </div>
  <p class={styles.state} aria-live="polite">{headline}</p>
  {#if bt?.supported}
    <form class={styles.name} onsubmit={rename}>
      <label for="bt-name">Имя в Bluetooth</label>
      <input id="bt-name" type="text" maxlength="32" autocomplete="off" bind:value={name} oninput={() => { nameTouched = true; }}>
      <button class="btn" type="submit" disabled={busy || !name.trim() || name.trim() === current}>Сохранить</button>
    </form>
    <div class={styles.actions}>
      <button class="btn primary" type="button" disabled={busy} onclick={() => act("pair")}>
        {@html icon("bluetooth")}{bt.discoverable ? "Ещё 2 минуты на подключение" : "Подключить устройство"}
      </button>
      {#if bt.powered}
        <button class="btn ghost" type="button" disabled={busy} onclick={() => act("off")}>Выключить Bluetooth</button>
      {/if}
    </div>
  {/if}
</section>
