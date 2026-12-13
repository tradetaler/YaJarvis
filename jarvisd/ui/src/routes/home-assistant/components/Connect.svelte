<script>
  import { api } from "#helpers/core.js";
  import { svg } from "./model.js";

  let { onconnected } = $props();

  let address = $state("");
  let token = $state("");
  let insecure = $state(false);
  let busy = $state(false);
  let error = $state("");

  let base = $derived.by(() => {
    try {
      const u = new URL(address.trim());
      return /^https?:$/.test(u.protocol) ? u.origin + u.pathname.replace(/\/$/, "") : "";
    } catch { return ""; }
  });
  let step = $derived(!base ? 1 : !token.trim() ? 2 : 3);

  async function connect(ev) {
    ev.preventDefault();
    if (busy || step < 3) return;
    busy = true;
    error = "";
    try {
      await api("PUT", "/api/home-assistant", { url: base, token: token.trim(), insecure_tls: insecure });
      token = "";
      await onconnected();
    } catch (e) {
      error = e.message;
    } finally {
      busy = false;
    }
  }
</script>

<form class="connect" onsubmit={connect}>
  <div class="hero">
    <span class="connect-logo">{@html svg("home")}</span>
    <div>
      <h2>Подключите Home Assistant</h2>
      <p>Джарвис будет включать свет, климат, пылесос и сценарии голосом. Дальше можно разложить устройства по комнатам и подсказать, что из них свет.</p>
    </div>
  </div>

  <ol class="steps">
    <li class:done={step > 1} class:cur={step === 1}>
      <span class="n">{#if step > 1}{@html svg("check")}{:else}1{/if}</span>
      <div class="f">
        <label for="hac-url">Адрес сервера</label>
        <input id="hac-url" type="text" inputmode="url" autocomplete="off" spellcheck="false" bind:value={address} placeholder="http://192.168.1.10:8123">
        <small>Тот же адрес, что открываете в браузере. Обычно порт 8123.</small>
      </div>
    </li>
    <li class:done={step > 2} class:cur={step === 2}>
      <span class="n">{#if step > 2}{@html svg("check")}{:else}2{/if}</span>
      <div class="f">
        <label for="hac-token">Долгосрочный токен</label>
        <input id="hac-token" type="password" autocomplete="off" bind:value={token} placeholder="Вставьте токен">
        <small>
          В Home Assistant: профиль → «Безопасность» → «Долгосрочные токены доступа» → «Создать токен».
          {#if base}<a href={base + "/profile/security"} target="_blank" rel="noopener">Открыть эту страницу {@html svg("ext", "ti")}</a>{/if}
          Чтобы Джарвис мог сам сохранять сценарии, токен нужен от администратора.
        </small>
      </div>
    </li>
    <li class:cur={step === 3}>
      <span class="n">3</span>
      <div class="f">
        <span class="lbl">Проверка</span>
        <label class="sw"><input type="checkbox" bind:checked={insecure}><span class="tr"></span>Самоподписанный HTTPS-сертификат</label>
        {#if error}<p class="err" role="alert">{error}</p>{/if}
        <div><button class="btn primary" disabled={busy || step < 3}>{busy ? "Подключаюсь…" : "Подключить и найти устройства"}</button></div>
      </div>
    </li>
  </ol>
</form>

<style>
  .connect { display: grid; gap: 28px; max-width: 680px; padding: 28px; border-radius: 20px; border: 1px solid var(--line);
    background: radial-gradient(120% 90% at 0% 0%, color-mix(in srgb, var(--acc) 14%, transparent), transparent 60%), var(--card); }
  .hero { display: flex; gap: 18px; align-items: flex-start; }
  .connect-logo { display: grid; place-items: center; flex: none; width: 56px; height: 56px; border-radius: 18px; background: var(--acc); color: var(--on-acc); }
  .connect-logo :global(.i) { width: 28px; height: 28px; }
  h2 { margin: 0; font-size: 22px; line-height: 28px; }
  .hero p { margin: 6px 0 0; color: var(--fg2); max-width: 52ch; }
  .steps { list-style: none; margin: 0; padding: 0; display: grid; gap: 0; }
  .steps li { display: grid; grid-template-columns: 32px minmax(0, 1fr); gap: 16px; position: relative; padding-bottom: 22px; }
  .steps li:last-child { padding-bottom: 0; }
  .steps li:not(:last-child)::before { content: ""; position: absolute; left: 15px; top: 34px; bottom: 4px; width: 2px; background: var(--line2); border-radius: 1px; }
  .steps li.done::before { background: var(--acc); }
  .n { display: grid; place-items: center; width: 32px; height: 32px; border-radius: 50%; background: var(--raise); color: var(--fg2); font-weight: 700; font-size: 14px; }
  .n :global(.i) { width: 16px; height: 16px; }
  .cur .n { background: var(--fg); color: var(--bg); }
  .done .n { background: var(--acc); color: var(--on-acc); }
  .steps li:not(.cur):not(.done) .f { opacity: .6; }
  small { color: var(--fg3); font-size: 12px; line-height: 1.5; }
  small a { color: var(--acc-ink); display: inline-flex; align-items: center; gap: 4px; }
  small :global(.ti) { width: 12px; height: 12px; }
  .err { color: var(--bad); margin: 0; font-size: 13px; }
  @media (max-width: 600px) { .connect { padding: 20px 16px; } .hero { flex-direction: column; } }
</style>
