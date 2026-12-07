<script>
  import { onMount } from "svelte";
  import { api, icon, toast } from "#helpers/core.js";
  import styles from "./VpnSubscriptions.module.css";

  let { state: snapshot, refresh } = $props();

  let subs = $derived(snapshot.vpn_subscriptions || []);
  let url = $state("");
  let name = $state("");
  let sendHwid = $state(false);
  let adding = $state(false);
  let busySub = $state({});
  let selecting = $state("");
  let pingResults = $state({});
  let aiResults = $state({});
  let expanded = $state({});
  let filters = $state({});
  let sortLatency = $state({});
  let scanProgress = $state({});
  let scanRunning = $state(false);
  let now = $state(Math.floor(Date.now() / 1000));
  let polling = false;
  let scanEpoch = 0;
  async function refreshChecks() {
    if (polling || scanRunning) return;
    polling = true;
    const epoch = scanEpoch;
    try {
      const result = await api("GET", "/api/vpn/ai-checks");
      if (!scanRunning && epoch === scanEpoch) aiResults = result.results || {};
    } catch { /* keep last visible results on transient panel error */ }
    finally { polling = false; }
  }
  onMount(() => {
    refreshChecks();
    const timer = setInterval(() => {
      now = Math.floor(Date.now() / 1000);
      if (!document.hidden) refreshChecks();
    }, 60000);
    const visible = () => { if (!document.hidden) { now = Math.floor(Date.now()/1000); refreshChecks(); } };
    document.addEventListener("visibilitychange", visible);
    return () => { clearInterval(timer); document.removeEventListener("visibilitychange",visible); };
  });
  function age(ts) {
    if (!ts) return "ещё не проверен";
    const m = Math.max(0, Math.floor((now - ts) / 60));
    if (m === 0) return "только что";
    if (m < 60) return `${m} мин назад`;
    const h = Math.floor(m / 60);
    if (h < 24) return `${h} ч назад`;
    return `${Math.floor(h / 24)} дн назад`;
  }
  function remembered(result) {
    return result?.confirmed || result;
  }
  function confirmedText(result) {
    if (!result?.confirmed || result.status === "available" || result.status === "region_blocked") return "";
    return `Последняя попытка: ${serviceLabel(result)} · ${age(result.checked_at)}`;
  }
  const serviceLabels = {
    available: "доступен", region_blocked: "регион заблокирован",
    auth_required: "нужна авторизация", auth_error: "ошибка авторизации",
    rate_limited: "лимит запросов", network_error: "нет ответа",
    unsupported: "не поддерживается", probe_unavailable: "тест недоступен",
    unknown: "не определено"
  };
  function serviceLabel(result) { return serviceLabels[result?.status] || "не проверен"; }
  function serviceClass(result) {
    return result?.status === "available" ? styles.ok : result?.status === "region_blocked" ? styles.bad : styles.warn;
  }
  function serviceTitle(result) {
    if (!result) return "Проверка ещё не выполнялась";
    return [serviceLabel(result), result.code ? `HTTP ${result.code}` : "", result.checked_at ? formatUpdated(result.checked_at) : ""].filter(Boolean).join(" · ");
  }

  function formatUpdated(ts) {
    if (!ts) return "";
    return new Date(ts * 1000).toLocaleString("ru-RU", {
      day: "2-digit",
      month: "2-digit",
      hour: "2-digit",
      minute: "2-digit",
    });
  }

  function isExpanded(sub) {
    const nodes = sub.nodes || [];
    const defaultOpen = subs.length <= 1 && nodes.length <= 12;
    return expanded[sub.id] ?? defaultOpen;
  }

  function toggleExpand(sub) {
    expanded = { ...expanded, [sub.id]: !isExpanded(sub) };
  }

  function visibleNodes(sub) {
    const query = (filters[sub.id] || "").trim().toLowerCase();
    const resMap = pingResults[sub.id] || {};
    let list = (sub.nodes || []).filter((n) => {
      if (!query) return true;
      return [n.name, n.host, n.network, n.security, n.sni]
        .filter(Boolean)
        .some((v) => String(v).toLowerCase().includes(query));
    });
    if (sortLatency[sub.id] && Object.keys(resMap).length > 0) {
      list = [...list].sort((a, b) => {
        if (!a.supported && b.supported) return 1;
        if (a.supported && !b.supported) return -1;
        const ra = resMap[a.id];
        const rb = resMap[b.id];
        const ma = ra?.ok ? ra.ms : Number.MAX_SAFE_INTEGER;
        const mb = rb?.ok ? rb.ms : Number.MAX_SAFE_INTEGER;
        if (ma !== mb) return ma - mb;
        return 0;
      });
    }
    return list;
  }

  async function addSubscription(event) {
    event.preventDefault();
    if (adding) return;
    const trimmedUrl = url.trim();
    if (!trimmedUrl) {
      toast("Вставьте ссылку подписки (http:// или https://)", true);
      return;
    }
    adding = true;
    try {
      const res = await api("POST", "/api/vpn/subscriptions", {
        url: trimmedUrl,
        name: name.trim(),
        send_hwid: sendHwid,
      });
      url = "";
      name = "";
      sendHwid = false;
      if (res.subscription?.id) {
        expanded = { ...expanded, [res.subscription.id]: true };
      }
      const skipped = res.skipped_other > 0 ? ` (пропущено других протоколов: ${res.skipped_other})` : "";
      toast(`Подписка добавлена · узлов: ${res.subscription?.count || 0}${skipped}`);
      await refresh();
    } catch (error) {
      toast(error.message, true);
    } finally {
      adding = false;
    }
  }

  async function refreshSub(sub, sendHwidOverride = null) {
    if (busySub[sub.id]) return;
    busySub = { ...busySub, [sub.id]: "refresh" };
    try {
      const body = sendHwidOverride === null ? {} : { send_hwid: sendHwidOverride };
      const res = await api("POST", `/api/vpn/subscriptions/${encodeURIComponent(sub.id)}/refresh`, body);
      const skipped = res.skipped_other > 0 ? ` (пропущено других: ${res.skipped_other})` : "";
      const verb = sendHwidOverride === null ? "Подписка обновлена" : `HWID ${sendHwidOverride ? "включён" : "выключен"}`;
      toast(`${verb} · узлов: ${res.subscription?.count || 0}${skipped}`);
      await refresh();
    } catch (error) {
      toast(error.message, true);
      await refresh();
    } finally {
      busySub = { ...busySub, [sub.id]: "" };
    }
  }

  async function pingSub(sub, checkServices = false) {
    if (busySub[sub.id] || scanRunning) return;
    scanRunning = true;
    scanEpoch++;
    busySub = { ...busySub, [sub.id]: checkServices ? "ai" : "ping" };
    expanded = { ...expanded, [sub.id]: true };
    const nodes = checkServices ? (sub.nodes || []).filter(n => n.supported) : (sub.nodes || []);
    const batchSize = checkServices ? 2 : 8;
    const results = {};
    scanProgress = { ...scanProgress, [sub.id]: { done: 0, total: nodes.length } };
    try {
      for (let i = 0; i < nodes.length; i += batchSize) {
        const res = await api("POST", `/api/vpn/subscriptions/${encodeURIComponent(sub.id)}/ping`, {
          node_ids: nodes.slice(i, i + batchSize).map(n => n.id), check_services: checkServices
        });
        Object.assign(results, res.results || {});
        if (checkServices) {
          aiResults = { ...aiResults, [sub.id]: { ...(aiResults[sub.id] || {}), ...results } };
        } else {
          pingResults = { ...pingResults, [sub.id]: { ...(pingResults[sub.id] || {}), ...results } };
        }
        scanProgress = { ...scanProgress, [sub.id]: { done: Math.min(i + batchSize, nodes.length), total: nodes.length } };
      }
      const entries = Object.values(results);
      if (checkServices) toast(`AI: проверено ${entries.length} узлов`);
      else toast(`TCP-пинг: доступно ${entries.filter(x => x.ok).length} из ${entries.length}`);
    } catch (error) {
      toast(error.message, true);
    } finally {
      busySub = { ...busySub, [sub.id]: "" };
      scanRunning = false;
      now = Math.floor(Date.now()/1000);
      await refreshChecks();
    }
  }

  async function setFingerprint(sub, event) {
    const select = event.currentTarget;
    const fingerprint = select.value;
    select.value = sub.fingerprint || "original";
    if (busySub[sub.id]) return;
    busySub = { ...busySub, [sub.id]: "fingerprint" };
    try {
      await api("POST", `/api/vpn/subscriptions/${encodeURIComponent(sub.id)}/fingerprint`, { fingerprint });
      pingResults = { ...pingResults, [sub.id]: {} };
      aiResults = { ...aiResults, [sub.id]: {} };
      scanEpoch++;
      await refresh();
      await refreshChecks();
    } catch (error) {
      toast(error.message, true);
    } finally {
      busySub = { ...busySub, [sub.id]: "" };
    }
  }

  async function removeSub(sub) {
    if (busySub[sub.id] || !confirm(`Удалить подписку «${sub.name}»?`)) return;
    busySub = { ...busySub, [sub.id]: "delete" };
    try {
      await api("DELETE", `/api/vpn/subscriptions/${encodeURIComponent(sub.id)}`);
      const nextPing = { ...pingResults };
      delete nextPing[sub.id];
      pingResults = nextPing;
      const nextAI = { ...aiResults };
      delete nextAI[sub.id];
      aiResults = nextAI;
      toast("Подписка удалена");
      await refresh();
    } catch (error) {
      toast(error.message, true);
    } finally {
      busySub = { ...busySub, [sub.id]: "" };
    }
  }

  async function selectNode(sub, node) {
    if (selecting || !node.supported) return;
    selecting = `${sub.id}:${node.id}`;
    try {
      await api("POST", `/api/vpn/subscriptions/${encodeURIComponent(sub.id)}/select`, {
        node_id: node.id,
      });
      toast(`Выбран узел: ${node.name || node.host}`);
      await refresh();
    } catch (error) {
      toast(error.message, true);
    } finally {
      selecting = "";
    }
  }
</script>

<div class={styles.wrap}>
  <div class={styles.head}>
    <h3>Подписки по URL</h3>
    {#if subs.length > 0}
      <small class="muted">Подписок: {subs.length}</small>
    {/if}
  </div>

  <form class={styles.addForm} onsubmit={addSubscription}>
    <div class={styles.addRow}>
      <input
        type="text"
        bind:value={url}
        placeholder="https://example.com/sub/…"
        autocomplete="off"
        autocapitalize="off"
        spellcheck="false"
        aria-label="URL подписки VPN"
        disabled={adding}
      />
      <input
        type="text"
        bind:value={name}
        maxlength="80"
        placeholder="Название (необязательно)"
        autocomplete="off"
        aria-label="Название подписки"
        disabled={adding}
      />
      <button type="submit" class="btn sm primary" disabled={adding}>
        {#if adding}<span class="spin"></span>Добавляю…{:else}{@html icon("plus")}Добавить подписку{/if}
      </button>
    </div>
    <label class={styles.hwidRow}>
      <input type="checkbox" bind:checked={sendHwid} disabled={adding} />
      <span>Отправлять HWID устройства (для подписок с лимитом устройств)</span>
    </label>
    <small class="muted">Пинг — только TCP-соединение с сервером. Gemini API и ChatGPT проверяются в фоне примерно раз в 4 часа, даже при закрытой панели. Последние подтверждённые статусы сохраняются после перезагрузки. Во время диалога фоновая проверка откладывается.</small>
    <small class="muted">Поддерживаются Base64 и обычный список <code>vless://</code>. Ссылка и ключи хранятся только на колонке и скрыты в диагностике.</small>
  </form>

  {#if subs.length > 0}
    <div class={styles.list}>
      {#each subs as sub (sub.id)}
        {@const open = isExpanded(sub)}
        {@const nodes = sub.nodes || []}
        {@const resMap = pingResults[sub.id] || {}}
        {@const hasPings = Object.keys(resMap).length > 0}
        {@const filtered = visibleNodes(sub)}
        {@const busy = busySub[sub.id] || ""}
        <div class={styles.sub}>
          <div class={styles.subHead}>
            <div class={styles.subInfo}>
              <div class={styles.subTitle}>
                <b>{sub.name}</b>
                <span class={styles.pill}>{sub.supported ?? nodes.length} / {sub.count ?? nodes.length} VLESS</span>
              </div>
              <small class={styles.subMeta}>
                {sub.url_masked}{#if sub.updated_at} · обновлено {formatUpdated(sub.updated_at)}{/if}
              </small>
            </div>
            <div class={styles.subActions}>
              <button type="button" class="btn sm" disabled={Boolean(busy)} onclick={() => refreshSub(sub)}>
                {#if busy === "refresh"}<span class="spin"></span>{:else}{@html icon("refresh")}{/if}Обновить
              </button>
              <button type="button" class="btn sm" disabled={Boolean(busy) || scanRunning || !nodes.length} onclick={() => pingSub(sub)}>
                {#if busy === "ping"}<span class="spin"></span>Пинг {scanProgress[sub.id]?.done ?? 0}/{nodes.length}{:else}Проверить пинг{/if}
              </button>
              <button type="button" class="btn sm ghost" disabled={Boolean(busy) || scanRunning || !nodes.some(n => n.supported)} onclick={() => pingSub(sub, true)}>
                {#if busy === "ai"}<span class="spin"></span>AI {scanProgress[sub.id]?.done ?? 0}/{scanProgress[sub.id]?.total ?? 0}{:else}Перепроверить регионы AI{/if}
              </button>
              <button type="button" class="btn sm ghost danger" disabled={Boolean(busy)} onclick={() => removeSub(sub)} aria-label={`Удалить подписку ${sub.name}`}>
                {@html icon("trash")}
              </button>
            </div>
          </div>

          {#if sub.error}<p class="err">{sub.error}</p>{/if}

          <div class={styles.subFoot}>
            <button type="button" class={["btn sm ghost", styles.toggleBtn]} onclick={() => toggleExpand(sub)}>
              {open ? `Скрыть узлы (${nodes.length})` : `Показать узлы (${nodes.length})`}
            </button>
            <label class={styles.hwidToggle}>
              <input
                type="checkbox"
                checked={Boolean(sub.send_hwid)}
                disabled={Boolean(busy)}
                onchange={() => refreshSub(sub, !sub.send_hwid)}
              />
              <span>Отправлять HWID</span>
            </label>
            <label class={styles.hwidToggle}>
              <span>Профиль TLS</span>
              <select value={sub.fingerprint || "original"} disabled={Boolean(busy)}
                onchange={(event) => setFingerprint(sub, event)}>
                <option value="original">Из подписки</option>
                <option value="chrome">Chrome</option>
                <option value="firefox">Firefox</option>
              </select>
            </label>
          </div>

          {#if open}
            {#if nodes.length > 8 || hasPings}
              <div class={styles.toolbar}>
                {#if nodes.length > 8}
                  <input
                    type="text"
                    class={styles.search}
                    placeholder="Поиск узла по имени, хосту, SNI…"
                    value={filters[sub.id] || ""}
                    oninput={(event) => {
                      filters = { ...filters, [sub.id]: event.currentTarget.value };
                    }}
                  />
                {/if}
                {#if hasPings}
                  <button
                    type="button"
                    class="btn sm"
                    class:primary={Boolean(sortLatency[sub.id])}
                    onclick={() => {
                      sortLatency = { ...sortLatency, [sub.id]: !sortLatency[sub.id] };
                    }}
                  >
                    По задержке
                  </button>
                {/if}
              </div>
            {/if}

            <div class={styles.nodes}>
              {#each filtered as node (node.id)}
                {@const ping = resMap[node.id]}
                {@const ai = aiResults[sub.id]?.[node.id]}
                {@const busySelect = selecting === `${sub.id}:${node.id}`}
                <div class={[styles.node, { [styles.active]: node.active, [styles.disabled]: !node.supported }]}>
                  <div class={styles.nodeInfo}>
                    <div class={styles.nodeTitle}>
                      <b>{node.name || node.host}</b>
                      {#if node.active}
                        <span class={[styles.pill, styles.acc]}>активен</span>
                      {/if}
                      {#if !node.supported}
                        <span class={[styles.pill, styles.warn]}>не поддерживается</span>
                      {/if}
                      {#if ping}
                        {#if ping.ok}
                          <span class={[styles.pill, styles.ok]}>{ping.ms} мс · {(ping.mode || "tcp").toUpperCase()}</span>
                        {:else}
                          <span class={[styles.pill, styles.bad]}>{ping.error || "нет связи"}</span>
                        {/if}
                      {/if}
                    </div>
                    <small class={styles.nodeMeta}>
                      {node.host}:{node.port} · {node.network || "tcp"} + {node.security || "none"}{#if node.sni} · {node.sni}{/if}
                    </small>
                    {#if node.supported}
                      <div class={styles.serviceStatus}>
                        <span class={[styles.pill, serviceClass(remembered(ai?.services?.gemini))]} title={serviceTitle(remembered(ai?.services?.gemini))}>Gemini API: {serviceLabel(remembered(ai?.services?.gemini))}</span>
                        {#if ai?.services?.gemini}<small class={styles.nodeMeta}>{age(remembered(ai.services.gemini).checked_at)}</small>{/if}
                        {#if confirmedText(ai?.services?.gemini)}<small class={styles.nodeMeta}>Gemini: {confirmedText(ai?.services?.gemini)}</small>{/if}
                        <span class={[styles.pill, serviceClass(remembered(ai?.services?.chatgpt))]} title={serviceTitle(remembered(ai?.services?.chatgpt))}>ChatGPT: {serviceLabel(remembered(ai?.services?.chatgpt))}</span>
                        {#if ai?.services?.chatgpt}<small class={styles.nodeMeta}>{age(remembered(ai.services.chatgpt).checked_at)}</small>{/if}
                        {#if confirmedText(ai?.services?.chatgpt)}<small class={styles.nodeMeta}>ChatGPT: {confirmedText(ai?.services?.chatgpt)}</small>{/if}
                      </div>
                    {/if}
                    {#if node.supported}<small class={styles.nodeMeta} title={formatUpdated(ai?.checked_at)}>{ai?.checked_at ? "AI: последняя попытка " + age(ai.checked_at) : "AI: ещё не проверен"}</small>{/if}
                    {#if !node.supported && node.error}
                      <span class={styles.nodeErr}>{node.error}</span>
                    {/if}
                  </div>
                  <div class={styles.nodeRight}>
                    <button
                      type="button"
                      class={["btn sm", { primary: !node.active }]}
                      disabled={!node.supported || node.active || Boolean(selecting)}
                      onclick={() => selectNode(sub, node)}
                    >
                      {#if busySelect}<span class="spin"></span>{:else if node.active}Выбран{:else}Выбрать{/if}
                    </button>
                  </div>
                </div>
              {:else}
                <p class="note">Подходящих узлов нет.</p>
              {/each}
            </div>
          {/if}
        </div>
      {/each}
    </div>
  {/if}
</div>
