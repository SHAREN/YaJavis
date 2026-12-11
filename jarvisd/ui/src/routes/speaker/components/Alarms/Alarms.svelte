<script module>
  const WEEKDAYS = ["Пн", "Вт", "Ср", "Чт", "Пт", "Сб", "Вс"];
  const DISMISS_MODES = [
    ["both", "Кнопка и голос", "Выключается как кнопкой паузы на колонке, так и голосом («стоп», «хватит»)."],
    ["button", "Только кнопка", "Голосовые команды не сработают: придётся физически нажать кнопку паузы на колонке."],
    ["voice", "Только голос", "Кнопка паузы на колонке не отключит сигнал: остановить можно голосом (или из панели)."],
  ];
  const FADE_OPTIONS = [
    [0, "Выкл"],
    [15, "15 с"],
    [30, "30 с"],
    [60, "60 с"],
    [120, "2 мин"],
  ];
  const SHIFT_STEPS = [5, 10, 15, 30];
  const DEFAULT_ALARM_VOLUME = 10;

  function normalizeVolume(volume) {
    const n = Number(volume);
    if (!Number.isFinite(n)) return DEFAULT_ALARM_VOLUME;
    return Math.min(10, Math.max(1, Math.round(n)));
  }

  function fadeDurationText(sec) {
    const s = Number(sec) || 0;
    if (s >= 60 && s % 60 === 0) return `${s / 60} мин`;
    return `${s} с`;
  }

  function formatBytes(n) {
    if (!Number.isFinite(n) || n <= 0) return "";
    return n < 1024 * 1024 ? `${Math.round(n / 1024)} КБ` : `${(n / (1024 * 1024)).toFixed(1)} МБ`;
  }

  function formatDays(days) {
    if (!Array.isArray(days) || days.length === 0) return "Один раз";
    const sorted = [...new Set(days)].filter((d) => d >= 0 && d <= 6).sort((a, b) => a - b);
    if (sorted.length === 7) return "Каждый день";
    if (sorted.join(",") === "0,1,2,3,4") return "Будни";
    if (sorted.join(",") === "5,6") return "Выходные";
    return sorted.map((d) => WEEKDAYS[d]).join(", ");
  }

  function formatFade(sec, volume = DEFAULT_ALARM_VOLUME) {
    const s = Number(sec) || 0;
    const v = normalizeVolume(volume);
    if (s <= 0) return `Громкость ${v}/10`;
    return `0 → ${v} за ${fadeDurationText(s)}`;
  }

  function dismissLabel(mode) {
    return DISMISS_MODES.find(([id]) => id === mode)?.[1] || "Кнопка и голос";
  }

  function dismissHint(mode) {
    return DISMISS_MODES.find(([id]) => id === mode)?.[2] || "";
  }

  function providerLabel(id) {
    if (id === "youtube") return "YouTube";
    if (id === "yandex-music") return "Яндекс Музыка";
    return id || "";
  }

  function initialSoundMode(alarm) {
    if (alarm?.stream_url) return "link";
    if (alarm?.sound?.custom) return "file";
    return "default";
  }

  function streamPlaceholder(providers) {
    const ids = new Set((providers || []).map((p) => p.id));
    if (ids.has("youtube") && ids.has("yandex-music")) {
      return "https://www.youtube.com/watch?v=... или https://music.yandex.ru/track/...";
    }
    if (ids.has("youtube")) {
      return "https://www.youtube.com/watch?v=... или playlist?list=...";
    }
    return "https://music.yandex.ru/track/... или /album/... или /playlists/...";
  }

  function streamProvidersSummary(providers) {
    return (providers || []).map((p) => providerLabel(p.id)).filter(Boolean).join(", ");
  }

  function defaultSoundSummary(sound) {
    if (sound?.stream_url) {
      return `Стрим: ${providerLabel(sound.stream_provider)}${sound.stream_available === false ? " (плагин выкл.)" : ""}`;
    }
    if (sound?.custom) return sound.name;
    return "Стандартная";
  }
</script>

<script>
  import { onMount } from "svelte";
  import { api, toast, upload } from "#helpers/core.js";
  import styles from "./Alarms.module.css";

  let { settings, pending, saveToggle, defaultSound = { custom: false }, onRefresh } = $props();

  const controller = new AbortController();
  const { signal } = controller;

  let items = $state.raw([]);
  let streamProviders = $state.raw([]);
  let ringing = $state.raw(null);
  let loaded = $state(false);
  let busy = $state(false);
  let testingId = $state("");
  let testTimer = null;
  let pollTimer = null;

  let creating = $state(false);
  let newForm = $state({
    time: "07:30",
    label: "",
    repeat_days: [],
    dismiss_mode: "both",
    fade_in_s: 30,
    volume: DEFAULT_ALARM_VOLUME,
    sound_mode: "default",
    stream_url: "",
  });
  let newFile = $state(null);
  let newFileInput = $state(null);

  let editingId = $state("");
  let editForm = $state({
    time: "07:30",
    label: "",
    repeat_days: [],
    dismiss_mode: "both",
    fade_in_s: 30,
    volume: DEFAULT_ALARM_VOLUME,
    sound_mode: "default",
    stream_url: "",
  });
  let itemFileInput = $state(null);
  let defaultFileInput = $state(null);
  let defaultSoundData = $state.raw(null);
  let effectiveDefaultSound = $derived(defaultSoundData || defaultSound || { custom: false });
  let defaultMode = $state("default");
  let defaultStreamUrl = $state("");
  let defaultDirty = $state(false);

  $effect(() => {
    const cur = effectiveDefaultSound;
    if (!defaultDirty) {
      defaultMode = initialSoundMode(cur);
      defaultStreamUrl = cur?.stream_url || "";
    }
  });

  let alarms = $derived(
    items
      .filter((item) => item.kind === "alarm")
      .slice()
      .sort((a, b) => {
        if (Boolean(a.enabled) !== Boolean(b.enabled)) return a.enabled ? -1 : 1;
        return (a.time || "").localeCompare(b.time || "") || (a.fire_at || 0) - (b.fire_at || 0);
      })
  );

  function clearTestTimer() {
    if (testTimer) {
      clearTimeout(testTimer);
      testTimer = null;
    }
  }

  function armTestTimer() {
    clearTestTimer();
    testTimer = setTimeout(() => {
      testingId = "";
      testTimer = null;
    }, 10500);
  }

  function schedulePoll() {
    if (pollTimer) clearTimeout(pollTimer);
    if (signal.aborted) return;
    pollTimer = setTimeout(() => {
      void fetchTimers(false).finally(schedulePoll);
    }, 5000);
  }

  async function fetchTimers(notifyOnError = false) {
    try {
      const data = await api("GET", "/api/timers", undefined, { signal });
      if (signal.aborted) return;
      items = Array.isArray(data?.items) ? data.items : [];
      streamProviders = Array.isArray(data?.stream_providers) ? data.stream_providers : [];
      if (data?.default_sound) defaultSoundData = data.default_sound;
      ringing = data?.ringing || null;
      loaded = true;
    } catch (error) {
      if (notifyOnError && !signal.aborted) toast(error.message, true);
    }
  }

  onMount(() => {
    void fetchTimers(false).finally(schedulePoll);
    return () => {
      if (pollTimer) clearTimeout(pollTimer);
      clearTestTimer();
      controller.abort();
    };
  });

  function toggleDay(form, day) {
    const has = form.repeat_days.includes(day);
    form.repeat_days = has
      ? form.repeat_days.filter((d) => d !== day)
      : [...form.repeat_days, day].sort((a, b) => a - b);
  }

  function openCreate() {
    creating = true;
    editingId = "";
    newFile = null;
    newForm = {
      time: "07:30",
      label: "",
      repeat_days: [],
      dismiss_mode: settings.alarm_button_only ? "button" : "both",
      fade_in_s: 30,
      volume: DEFAULT_ALARM_VOLUME,
      sound_mode: "default",
      stream_url: "",
    };
  }

  function alarmForm(alarm) {
    return {
      time: alarm.time || "07:30",
      label: alarm.label || "",
      repeat_days: Array.isArray(alarm.repeat_days) ? [...alarm.repeat_days] : [],
      dismiss_mode: alarm.dismiss_mode || "both",
      fade_in_s: Number.isFinite(alarm.fade_in_s) ? alarm.fade_in_s : 30,
      volume: normalizeVolume(alarm.volume),
      sound_mode: initialSoundMode(alarm),
      stream_url: alarm.stream_url || "",
    };
  }

  function openEdit(alarm) {
    if (editingId === alarm.id) {
      editingId = "";
      return;
    }
    creating = false;
    editingId = alarm.id;
    editForm = alarmForm(alarm);
  }

  function alarmChanges(form) {
    return {
      time: form.time,
      label: form.label.trim(),
      repeat_days: form.repeat_days,
      dismiss_mode: form.dismiss_mode,
      fade_in_s: form.fade_in_s,
      volume: normalizeVolume(form.volume),
      stream_url: form.sound_mode === "link" ? form.stream_url.trim() : "",
    };
  }

  function canSaveEdit(alarm) {
    return !busy && Boolean(editForm.time) && (editForm.sound_mode !== "link" || Boolean(editForm.stream_url.trim()))
      && ((editForm.sound_mode === "default" && alarm.sound?.custom)
        || JSON.stringify(alarmChanges(editForm)) !== JSON.stringify(alarmChanges(alarmForm(alarm))));
  }

  async function submitCreate(event) {
    event?.preventDefault();
    if (busy) return;
    if (!newForm.time) {
      toast("Укажите время будильника", true);
      return;
    }
    if (newForm.sound_mode === "link" && !newForm.stream_url.trim()) {
      toast("Укажите ссылку на YouTube или Яндекс Музыку", true);
      return;
    }
    busy = true;
    try {
      const res = await api("POST", "/api/timers", {
        kind: "alarm",
        time: newForm.time,
        label: newForm.label.trim(),
        repeat_days: newForm.repeat_days,
        dismiss_mode: newForm.dismiss_mode,
        fade_in_s: newForm.fade_in_s,
        volume: normalizeVolume(newForm.volume),
        ...(newForm.sound_mode === "link" ? { stream_url: newForm.stream_url.trim() } : {}),
      }, { signal });
      const createdId = res?.item?.id;
      if (createdId && newForm.sound_mode === "file" && newFile) {
        await upload(
          "POST",
          "/api/timers/" + encodeURIComponent(createdId) + "/sound?name=" + encodeURIComponent(newFile.name),
          newFile,
          { signal }
        );
      }
      creating = false;
      newFile = null;
      await fetchTimers(true);
      if (!signal.aborted) toast("Будильник создан");
    } catch (error) {
      if (!signal.aborted) toast(error.message, true);
    } finally {
      busy = false;
    }
  }

  async function saveEdit(alarm) {
    if (!canSaveEdit(alarm)) return;
    busy = true;
    try {
      const res = await api("PUT", "/api/timers/" + encodeURIComponent(alarm.id), alarmChanges(editForm), { signal });
      if (editForm.sound_mode === "default" && alarm.sound?.custom) {
        await api("DELETE", "/api/timers/" + encodeURIComponent(alarm.id) + "/sound", undefined, { signal });
        await fetchTimers(true);
      } else if (Array.isArray(res?.items)) {
        items = res.items;
      }
      editingId = "";
      if (!signal.aborted) toast("Настройки будильника сохранены");
    } catch (error) {
      if (!signal.aborted) toast(error.message, true);
    } finally {
      busy = false;
    }
  }

  async function toggleEnabled(alarm, event) {
    const input = event.currentTarget;
    const enabled = input.checked;
    input.checked = !!alarm.enabled;
    if (busy) return;
    busy = true;
    try {
      const res = await api("PUT", "/api/timers/" + encodeURIComponent(alarm.id), { enabled }, { signal });
      if (Array.isArray(res?.items)) items = res.items;
      if (!signal.aborted) toast(enabled ? "Будильник включён" : "Будильник выключен");
    } catch (error) {
      if (!signal.aborted) toast(error.message, true);
    } finally {
      busy = false;
    }
  }

  async function shiftAlarm(alarm, minutes) {
    if (busy) return;
    busy = true;
    try {
      const res = await api("PUT", "/api/timers/" + encodeURIComponent(alarm.id), { shift_minutes: minutes }, { signal });
      if (Array.isArray(res?.items)) items = res.items;
      if (editingId === alarm.id && res?.item?.time) {
        editForm.time = res.item.time;
      }
      if (!signal.aborted) {
        toast(`Будильник перенесён на ${res?.item?.time || ""}`.trim());
      }
    } catch (error) {
      if (!signal.aborted) toast(error.message, true);
    } finally {
      busy = false;
    }
  }

  async function deleteAlarm(alarm) {
    const title = alarm.label ? `«${alarm.label}» (${alarm.time})` : `на ${alarm.time}`;
    if (busy || !confirm(`Удалить будильник ${title}?`)) return;
    busy = true;
    try {
      await api("DELETE", "/api/timers/" + encodeURIComponent(alarm.id), undefined, { signal });
      if (editingId === alarm.id) editingId = "";
      if (testingId === alarm.id) {
        testingId = "";
        clearTestTimer();
      }
      await fetchTimers(true);
      if (!signal.aborted) toast("Будильник удалён");
    } catch (error) {
      if (!signal.aborted) toast(error.message, true);
    } finally {
      busy = false;
    }
  }

  async function dismissRinging() {
    if (busy) return;
    busy = true;
    try {
      await api("POST", "/api/timers/dismiss", undefined, { signal });
      await fetchTimers(true);
      if (!signal.aborted) toast("Будильник остановлен");
    } catch (error) {
      if (!signal.aborted) toast(error.message, true);
    } finally {
      busy = false;
    }
  }

  function validateAudioFile(file) {
    if (!file) return false;
    if (file.size > 8 * 1024 * 1024) {
      toast("Файл больше 8 МБ: выберите покороче или сожмите в MP3", true);
      return false;
    }
    return true;
  }

  function onPickNewFile(event) {
    const input = event.currentTarget;
    const file = input.files?.[0];
    input.value = "";
    if (!validateAudioFile(file)) return;
    newFile = file;
  }

  async function onPickItemFile(event, alarmId) {
    const input = event.currentTarget;
    const file = input.files?.[0];
    input.value = "";
    if (!validateAudioFile(file) || busy) return;
    busy = true;
    try {
      await upload(
        "POST",
        "/api/timers/" + encodeURIComponent(alarmId) + "/sound?name=" + encodeURIComponent(file.name),
        file,
        { signal }
      );
      if (editingId === alarmId) {
        editForm.sound_mode = "file";
        editForm.stream_url = "";
      }
      await fetchTimers(true);
      if (!signal.aborted) toast("Мелодия для будильника загружена");
    } catch (error) {
      if (!signal.aborted) toast(error.message, true);
    } finally {
      busy = false;
    }
  }

  async function deleteItemSound(alarmId) {
    if (busy || !confirm("Убрать личную мелодию этого будильника и использовать общую по умолчанию?")) return;
    busy = true;
    try {
      await api("DELETE", "/api/timers/" + encodeURIComponent(alarmId) + "/sound", undefined, { signal });
      if (testingId === alarmId) {
        testingId = "";
        clearTestTimer();
      }
      if (editingId === alarmId) {
        editForm.sound_mode = "default";
      }
      await fetchTimers(true);
      if (!signal.aborted) toast("Возвращена общая мелодия по умолчанию");
    } catch (error) {
      if (!signal.aborted) toast(error.message, true);
    } finally {
      busy = false;
    }
  }

  async function testStreamLink(endpoint, url, testKey) {
    if (busy) return;
    if (testingId !== testKey && !url.trim()) {
      toast("Укажите ссылку на YouTube или Яндекс Музыку", true);
      return;
    }
    busy = true;
    try {
      const res = await api(
        "POST",
        endpoint,
        { stream_url: testingId === testKey ? "" : url.trim() },
        { signal }
      );
      testingId = res?.playing ? testKey : "";
      if (testingId) armTestTimer();
      else clearTestTimer();
    } catch (error) {
      if (!signal.aborted) toast(error.message, true);
    } finally {
      busy = false;
    }
  }

  async function testItemSound(alarmId) {
    if (busy) return;
    if (testingId !== alarmId && editForm.sound_mode === "link") {
      await testStreamLink(
        "/api/timers/" + encodeURIComponent(alarmId) + "/sound/test",
        editForm.stream_url,
        alarmId
      );
      return;
    }
    busy = true;
    try {
      const payload =
        testingId !== alarmId && editForm.sound_mode === "default"
          ? { use_default: true }
          : { stream_url: "" };
      const res = await api(
        "POST",
        "/api/timers/" + encodeURIComponent(alarmId) + "/sound/test",
        payload,
        { signal }
      );
      testingId = res?.playing ? alarmId : "";
      if (testingId) armTestTimer();
      else clearTestTimer();
    } catch (error) {
      if (!signal.aborted) toast(error.message, true);
    } finally {
      busy = false;
    }
  }

  async function onPickDefaultFile(event) {
    const input = event.currentTarget;
    const file = input.files?.[0];
    input.value = "";
    if (!validateAudioFile(file) || busy) return;
    busy = true;
    try {
      const res = await upload("POST", "/api/timers/alarm-sound?name=" + encodeURIComponent(file.name), file, { signal });
      defaultSoundData = res;
      defaultDirty = false;
      defaultMode = "file";
      await onRefresh?.();
      if (!signal.aborted) toast("Общая мелодия будильника обновлена");
    } catch (error) {
      if (!signal.aborted) toast(error.message, true);
    } finally {
      busy = false;
    }
  }

  async function saveDefaultStream() {
    if (busy) return;
    const url = defaultStreamUrl.trim();
    if (!url) {
      toast("Укажите ссылку на YouTube или Яндекс Музыку", true);
      return;
    }
    busy = true;
    try {
      const res = await api("PUT", "/api/timers/alarm-sound", { stream_url: url }, { signal });
      defaultSoundData = res;
      defaultDirty = false;
      defaultMode = "link";
      await onRefresh?.();
      if (!signal.aborted) toast("Общая ссылка будильника сохранена");
    } catch (error) {
      if (!signal.aborted) toast(error.message, true);
    } finally {
      busy = false;
    }
  }

  async function clearDefaultStream() {
    if (busy) return;
    busy = true;
    try {
      const res = await api("PUT", "/api/timers/alarm-sound", { stream_url: "" }, { signal });
      defaultSoundData = res;
      defaultMode = "default";
      defaultStreamUrl = "";
      defaultDirty = false;
      if (testingId === "default") {
        testingId = "";
        clearTestTimer();
      }
      await onRefresh?.();
      if (!signal.aborted) toast("Возвращена стандартная мелодия");
    } catch (error) {
      if (!signal.aborted) toast(error.message, true);
    } finally {
      busy = false;
    }
  }

  async function testDefaultSound() {
    if (busy) return;
    busy = true;
    try {
      const res = await api("POST", "/api/timers/alarm-sound/test", undefined, { signal });
      testingId = res?.playing ? "default" : "";
      if (testingId) armTestTimer();
      else clearTestTimer();
    } catch (error) {
      if (!signal.aborted) toast(error.message, true);
    } finally {
      busy = false;
    }
  }

  async function deleteDefaultSound() {
    if (busy || !confirm("Вернуть стандартную мелодию будильника по умолчанию?")) return;
    busy = true;
    try {
      const res = await api("DELETE", "/api/timers/alarm-sound", undefined, { signal });
      defaultSoundData = res;
      defaultDirty = false;
      defaultMode = "default";
      defaultStreamUrl = "";
      if (testingId === "default") {
        testingId = "";
        clearTestTimer();
      }
      await onRefresh?.();
      if (!signal.aborted) toast("Возвращена стандартная мелодия");
    } catch (error) {
      if (!signal.aborted) toast(error.message, true);
    } finally {
      busy = false;
    }
  }
</script>

<section class="sec" id="alarms">
  <div class="sec-h">
    <h2>Будильники</h2>
    <p>Список всех будильников на колонке: включение, перенос, режим выключения, своя музыка и плавное нарастание громкости.</p>
  </div>
  <div class="sec-b">
    {#if ringing && ringing.kind === "alarm"}
      <div class={styles.ringingBanner} role="alert">
        <div class={styles.ringingInfo}>
          <b>Сейчас звонит будильник {ringing.time || ""}{ringing.label ? ` (${ringing.label})` : ""}</b>
          <span>Режим отключения: {dismissLabel(ringing.dismiss_mode)}</span>
        </div>
        <button type="button" class="btn sm primary" disabled={busy} onclick={dismissRinging}>Остановить</button>
      </div>
    {/if}

    <div class={styles.headActions}>
      <span class="muted">
        {#if !loaded}
          Загружаю список будильников…
        {:else if alarms.length === 0}
          Активных и сохранённых будильников пока нет
        {:else}
          Всего будильников: {alarms.length}
        {/if}
      </span>
      {#if !creating}
        <button type="button" class="btn sm primary" disabled={busy} onclick={openCreate}>+ Добавить будильник</button>
      {/if}
    </div>

    {#if creating}
      <form class={styles.createCard} onsubmit={submitCreate}>
        <div class={styles.rowGrid}>
          <div class="f">
            <label for="alarm-new-time">Время</label>
            <input id="alarm-new-time" class={styles.timeInput} type="time" bind:value={newForm.time} required>
          </div>
          <div class="f">
            <label for="alarm-new-label">Название (необязательно)</label>
            <input id="alarm-new-label" type="text" maxlength="80" placeholder="Например, Работа или Зал" bind:value={newForm.label}>
          </div>
        </div>

        <div class="f">
          <span class="lbl">Дни повтора</span>
          <div class={styles.days}>
            {#each WEEKDAYS as dayName, idx (idx)}
              <button type="button" class={[styles.dayBtn, newForm.repeat_days.includes(idx) && styles.dayBtnOn]}
                aria-pressed={newForm.repeat_days.includes(idx)} onclick={() => toggleDay(newForm, idx)}>{dayName}</button>
            {/each}
          </div>
          <div class={styles.presetRow}>
            <button type="button" class={styles.presetBtn} onclick={() => { newForm.repeat_days = []; }}>Один раз</button>
            <button type="button" class={styles.presetBtn} onclick={() => { newForm.repeat_days = [0, 1, 2, 3, 4]; }}>Будни</button>
            <button type="button" class={styles.presetBtn} onclick={() => { newForm.repeat_days = [0, 1, 2, 3, 4, 5, 6]; }}>Каждый день</button>
          </div>
        </div>

        <div class="f">
          <span class="lbl">Как выключать («Стоп» и кнопка)</span>
          <div class="seg" role="group" aria-label="Режим выключения нового будильника">
            {#each DISMISS_MODES as [id, label] (id)}
              <button type="button" class:on={newForm.dismiss_mode === id} aria-pressed={newForm.dismiss_mode === id}
                onclick={() => { newForm.dismiss_mode = id; }}>{label}</button>
            {/each}
          </div>
          <p class="note">{dismissHint(newForm.dismiss_mode)}</p>
        </div>

        <div class="f">
          <span class="lbl">Плавное увеличение громкости</span>
          <div class="seg" role="group" aria-label="Плавный старт нового будильника">
            {#each FADE_OPTIONS as [sec, label] (sec)}
              <button type="button" class:on={newForm.fade_in_s === sec} aria-pressed={newForm.fade_in_s === sec}
                onclick={() => { newForm.fade_in_s = sec; }}>{label}</button>
            {/each}
          </div>
        </div>

        <div class="f">
          <label for="alarm-new-volume">
            <span>Громкость будильника</span>
            <b class="val">{normalizeVolume(newForm.volume)} из 10</b>
          </label>
          <input id="alarm-new-volume" type="range" min="1" max="10" step="1"
            value={normalizeVolume(newForm.volume)}
            oninput={(event) => { newForm.volume = normalizeVolume(event.currentTarget.value); }}>
          <div class={styles.volScale}><span>1 (тихо)</span><span>10 (максимум)</span></div>
          <p class="note">
            {#if newForm.fade_in_s > 0}
              Колонка плавно поднимет громкость с 0 до {normalizeVolume(newForm.volume)} из 10 за {fadeDurationText(newForm.fade_in_s)}, а после отключения вернёт прежнюю.
            {:else}
              Будильник сразу включится на {normalizeVolume(newForm.volume)} из 10, а после отключения вернёт прежнюю громкость.
            {/if}
          </p>
        </div>

        <div class={styles.soundSubbox}>
          <div class={styles.soundHead}>
            <span>Музыка этого будильника</span>
          </div>
          <div class="seg" role="group" aria-label="Источник музыки нового будильника">
            <button type="button" class:on={newForm.sound_mode === "default"}
              onclick={() => { newForm.sound_mode = "default"; }}>По умолчанию</button>
            <button type="button" class:on={newForm.sound_mode === "file"}
              onclick={() => { newForm.sound_mode = "file"; }}>Свой файл</button>
            {#if streamProviders.length > 0}
              <button type="button" class:on={newForm.sound_mode === "link"}
                onclick={() => { newForm.sound_mode = "link"; }}>Ссылка</button>
            {/if}
          </div>
          {#if newForm.sound_mode === "file"}
            <div class={styles.soundHead}>
              <span>Файл: <b>{newFile ? newFile.name : "не выбран"}</b></span>
            </div>
            <input type="file" bind:this={newFileInput}
              accept=".mp3,.wav,.ogg,.opus,audio/mpeg,audio/wav,audio/x-wav,audio/ogg,audio/opus"
              hidden onchange={onPickNewFile}>
            <div class="row">
              <button type="button" class="btn sm" disabled={busy} onclick={() => newFileInput?.click()}>
                {newFile ? "Выбрать другой файл" : "Выбрать файл (MP3 / WAV / Ogg)"}
              </button>
              {#if newFile}
                <button type="button" class="btn sm ghost" disabled={busy} onclick={() => { newFile = null; }}>Убрать файл</button>
              {/if}
            </div>
          {:else if newForm.sound_mode === "link"}
            <div class="f">
              <label for="alarm-new-stream-url">Ссылка на трек или плейлист</label>
              <input id="alarm-new-stream-url" class={styles.urlInput} type="url"
                placeholder={streamPlaceholder(streamProviders)} bind:value={newForm.stream_url}>
            </div>
            <div class="row">
              <button type="button" class="btn sm ghost" disabled={busy}
                onclick={() => void testStreamLink("/api/timers/alarm-sound/test", newForm.stream_url, "create")}>
                {testingId === "create" ? "Остановить" : "Проверить"}
              </button>
            </div>
            <p class="note">
              Доступно через плагины: {streamProvidersSummary(streamProviders)}. Если поток не запустится, будильник всё равно сработает со стандартным сигналом.
            </p>
          {:else}
            <p class="note">
              Будет играть общая мелодия по умолчанию ({defaultSoundSummary(effectiveDefaultSound)}).
            </p>
          {/if}
        </div>

        <div class="row">
          <button type="submit" class="btn primary" disabled={busy}>{busy ? "Создаю…" : "Создать"}</button>
          <button type="button" class="btn ghost" disabled={busy} onclick={() => { creating = false; newFile = null; }}>Отмена</button>
        </div>
      </form>
    {/if}

    {#if loaded && alarms.length === 0 && !creating}
      <div class={styles.empty}>
        Нажмите «+ Добавить будильник» выше или скажите Джарвису: «поставь будильник на 7:30».
      </div>
    {:else if alarms.length > 0}
      <div class={styles.list}>
        {#each alarms as alarm (alarm.id)}
          {@const isOpen = editingId === alarm.id}
          <article class={[styles.card, !alarm.enabled && styles.cardOff, isOpen && styles.cardOpen]}>
            <div class={styles.cardTop}>
              <div class={styles.cardMain}>
                <span class={styles.timeBig}>{alarm.time || "--:--"}</span>
                {#if alarm.label}
                  <span class={styles.cardTitle}>{alarm.label}</span>
                {/if}
              </div>
              <div class={styles.cardRight}>
                <label class="sw" title={alarm.enabled ? "Выключить будильник" : "Включить будильник"}>
                  <input type="checkbox" checked={!!alarm.enabled} disabled={busy}
                    aria-label={`Включить будильник ${alarm.time || ""}`}
                    onchange={(event) => void toggleEnabled(alarm, event)}>
                  <span class="tr"></span>
                </label>
              </div>
            </div>

            <div class={styles.metaRow}>
              <span class={styles.pill}>{formatDays(alarm.repeat_days)}</span>
              <span class={[styles.pill, alarm.dismiss_mode === "button" ? styles.pillAcc : alarm.dismiss_mode === "voice" ? styles.pillOk : ""]}>
                {dismissLabel(alarm.dismiss_mode)}
              </span>
              <span class={styles.pill}>{formatFade(alarm.fade_in_s, alarm.volume)}</span>
              {#if alarm.stream_url}
                <span class={[styles.pill, alarm.stream_available ? styles.pillOk : styles.pillWarn]} title={alarm.stream_url}>
                  Стрим: {providerLabel(alarm.stream_provider)}{alarm.stream_available ? "" : " (плагин выкл.)"}
                </span>
              {:else if alarm.sound?.custom}
                <span class={styles.pill} title={alarm.sound.name}>Трек: {alarm.sound.name}</span>
              {/if}
            </div>

            <div class={styles.cardActions}>
              <button type="button" class="btn sm" disabled={busy} onclick={() => void shiftAlarm(alarm, 10)}>+10 мин</button>
              <button type="button" class="btn sm ghost" disabled={busy} onclick={() => openEdit(alarm)}>
                {isOpen ? "Свернуть" : "Настроить"}
              </button>
              <button type="button" class="btn sm ghost danger" disabled={busy} onclick={() => void deleteAlarm(alarm)}>Удалить</button>
            </div>

            {#if isOpen}
              <div class={styles.editor}>
                <div class={styles.rowGrid}>
                  <div class="f">
                    <label for={"alarm-time-" + alarm.id}>Время</label>
                    <input id={"alarm-time-" + alarm.id} class={styles.timeInput} type="time" bind:value={editForm.time}>
                  </div>
                  <div class="f">
                    <label for={"alarm-label-" + alarm.id}>Название</label>
                    <input id={"alarm-label-" + alarm.id} type="text" maxlength="80" placeholder="Название будильника" bind:value={editForm.label}>
                  </div>
                </div>

                <div class="f">
                  <span class="lbl">Быстрый перенос</span>
                  <div class={styles.presetRow}>
                    {#each SHIFT_STEPS as mins (mins)}
                      <button type="button" class={styles.presetBtn} disabled={busy}
                        onclick={() => void shiftAlarm(alarm, mins)}>+{mins} мин</button>
                    {/each}
                  </div>
                </div>

                <div class="f">
                  <span class="lbl">Дни повтора</span>
                  <div class={styles.days}>
                    {#each WEEKDAYS as dayName, idx (idx)}
                      <button type="button" class={[styles.dayBtn, editForm.repeat_days.includes(idx) && styles.dayBtnOn]}
                        aria-pressed={editForm.repeat_days.includes(idx)} onclick={() => toggleDay(editForm, idx)}>{dayName}</button>
                    {/each}
                  </div>
                  <div class={styles.presetRow}>
                    <button type="button" class={styles.presetBtn} onclick={() => { editForm.repeat_days = []; }}>Один раз</button>
                    <button type="button" class={styles.presetBtn} onclick={() => { editForm.repeat_days = [0, 1, 2, 3, 4]; }}>Будни</button>
                    <button type="button" class={styles.presetBtn} onclick={() => { editForm.repeat_days = [0, 1, 2, 3, 4, 5, 6]; }}>Каждый день</button>
                  </div>
                </div>

                <div class="f">
                  <span class="lbl">Режим выключения («Стоп» и кнопка)</span>
                  <div class="seg" role="group" aria-label="Режим выключения будильника">
                    {#each DISMISS_MODES as [id, label] (id)}
                      <button type="button" class:on={editForm.dismiss_mode === id} aria-pressed={editForm.dismiss_mode === id}
                        onclick={() => { editForm.dismiss_mode = id; }}>{label}</button>
                    {/each}
                  </div>
                  <p class="note">{dismissHint(editForm.dismiss_mode)}</p>
                </div>

                <div class="f">
                  <span class="lbl">Плавное увеличение громкости</span>
                  <div class="seg" role="group" aria-label="Плавный старт будильника">
                    {#each FADE_OPTIONS as [sec, label] (sec)}
                      <button type="button" class:on={editForm.fade_in_s === sec} aria-pressed={editForm.fade_in_s === sec}
                        onclick={() => { editForm.fade_in_s = sec; }}>{label}</button>
                    {/each}
                  </div>
                </div>

                <div class="f">
                  <label for={"alarm-volume-" + alarm.id}>
                    <span>Громкость будильника</span>
                    <b class="val">{normalizeVolume(editForm.volume)} из 10</b>
                  </label>
                  <input id={"alarm-volume-" + alarm.id} type="range" min="1" max="10" step="1"
                    value={normalizeVolume(editForm.volume)}
                    oninput={(event) => { editForm.volume = normalizeVolume(event.currentTarget.value); }}>
                  <div class={styles.volScale}><span>1 (тихо)</span><span>10 (максимум)</span></div>
                  <p class="note">
                    {#if editForm.fade_in_s > 0}
                      Колонка плавно поднимет громкость с 0 до {normalizeVolume(editForm.volume)} из 10 за {fadeDurationText(editForm.fade_in_s)}, а после отключения вернёт прежнюю.
                    {:else}
                      Будильник сразу включится на {normalizeVolume(editForm.volume)} из 10, а после отключения вернёт прежнюю громкость.
                    {/if}
                  </p>
                </div>

                <div class={styles.soundSubbox}>
                  <div class={styles.soundHead}>
                    <span>Музыка этого будильника</span>
                  </div>
                  <div class="seg" role="group" aria-label="Источник музыки будильника">
                    <button type="button" class:on={editForm.sound_mode === "default"}
                      onclick={() => { editForm.sound_mode = "default"; }}>По умолчанию</button>
                    <button type="button" class:on={editForm.sound_mode === "file"}
                      onclick={() => { editForm.sound_mode = "file"; }}>Свой файл</button>
                    {#if streamProviders.length > 0 || alarm.stream_url || editForm.sound_mode === "link"}
                      <button type="button" class:on={editForm.sound_mode === "link"}
                        onclick={() => { editForm.sound_mode = "link"; }}>Ссылка</button>
                    {/if}
                  </div>
                  {#if editForm.sound_mode === "file"}
                    <div class={styles.soundHead}>
                      <span>
                        Файл:
                        <b>{alarm.sound?.custom ? alarm.sound.name : "Не загружен"}</b>
                        {#if alarm.sound?.custom && alarm.sound?.size_bytes}
                          ({alarm.sound.format?.toUpperCase() || "AUDIO"} · {formatBytes(alarm.sound.size_bytes)})
                        {/if}
                      </span>
                    </div>
                    <input type="file" bind:this={itemFileInput}
                      accept=".mp3,.wav,.ogg,.opus,audio/mpeg,audio/wav,audio/x-wav,audio/ogg,audio/opus"
                      hidden onchange={(event) => void onPickItemFile(event, alarm.id)}>
                    <div class="row">
                      <button type="button" class="btn sm" disabled={busy} onclick={() => itemFileInput?.click()}>
                        {alarm.sound?.custom ? "Заменить музыку" : "Загрузить свою музыку"}
                      </button>
                      <button type="button" class="btn sm ghost" disabled={busy} onclick={() => void testItemSound(alarm.id)}>
                        {testingId === alarm.id ? "Остановить" : "Проверить"}
                      </button>
                      {#if alarm.sound?.custom}
                        <button type="button" class="btn sm ghost" disabled={busy} onclick={() => void deleteItemSound(alarm.id)}>
                          Сбросить на общую
                        </button>
                      {/if}
                    </div>
                    <p class="note">MP3, WAV или Ogg Opus до 8 МБ (хранится на колонке локально).</p>
                  {:else if editForm.sound_mode === "link"}
                    <div class="f">
                      <label for={"alarm-stream-url-" + alarm.id}>Ссылка на трек или плейлист</label>
                      <input id={"alarm-stream-url-" + alarm.id} class={styles.urlInput} type="url"
                        placeholder={streamPlaceholder(streamProviders)} bind:value={editForm.stream_url}>
                    </div>
                    {#if alarm.stream_url && alarm.stream_available === false}
                      <p class="note" style="color: var(--warn);">
                        Плагин «{providerLabel(alarm.stream_provider)}» сейчас выключен. При срабатывании включится стандартный сигнал будильника.
                      </p>
                    {/if}
                    <div class="row">
                      <button type="button" class="btn sm ghost" disabled={busy} onclick={() => void testItemSound(alarm.id)}>
                        {testingId === alarm.id ? "Остановить" : "Проверить"}
                      </button>
                      <button type="button" class="btn sm ghost" disabled={busy}
                        onclick={() => { editForm.sound_mode = "default"; editForm.stream_url = ""; }}>
                        Убрать ссылку
                      </button>
                    </div>
                    <p class="note">
                      {#if streamProviders.length > 0}
                        Доступно через плагины: {streamProvidersSummary(streamProviders)}. Если стримить не получится, будильник всё равно сработает со стандартным сигналом.
                      {:else}
                        Активные плагины YouTube и Яндекс Музыки сейчас не найдены. Если стримить не получится, будильник сработает со стандартным сигналом.
                      {/if}
                    </p>
                  {:else}
                    <div class={styles.soundHead}>
                      <span>Общая мелодия по умолчанию: <b>{defaultSoundSummary(effectiveDefaultSound)}</b></span>
                    </div>
                    <div class="row">
                      <button type="button" class="btn sm ghost" disabled={busy} onclick={() => void testItemSound(alarm.id)}>
                        {testingId === alarm.id ? "Остановить" : "Проверить"}
                      </button>
                    </div>
                  {/if}
                </div>

                <div class="row">
                  <button type="button" class="btn primary save" disabled={!canSaveEdit(alarm)} onclick={() => void saveEdit(alarm)}>
                    {busy ? "Сохраняю…" : "Сохранить"}
                  </button>
                  <button type="button" class="btn ghost" disabled={busy} onclick={() => { editingId = ""; }}>Закрыть</button>
                </div>
              </div>
            {/if}
          </article>
        {/each}
      </div>
    {/if}

    <div class={styles.defaultsBox}>
      <div class="wr-head">
        <span>
          Общая мелодия по умолчанию: <b>{defaultSoundSummary(effectiveDefaultSound)}</b>
          {#if effectiveDefaultSound.custom && effectiveDefaultSound.size_bytes}
            ({effectiveDefaultSound.format?.toUpperCase() || "AUDIO"} · {formatBytes(effectiveDefaultSound.size_bytes)})
          {/if}
        </span>
      </div>

      <div class="seg" role="group" aria-label="Источник общей мелодии будильника">
        <button type="button" class:on={defaultMode === "default"}
          onclick={() => { defaultMode = "default"; }}>Стандартная</button>
        <button type="button" class:on={defaultMode === "file"}
          onclick={() => { defaultMode = "file"; }}>Свой файл</button>
        {#if streamProviders.length > 0 || effectiveDefaultSound.stream_url || defaultMode === "link"}
          <button type="button" class:on={defaultMode === "link"}
            onclick={() => { defaultMode = "link"; }}>Ссылка</button>
        {/if}
      </div>

      {#if defaultMode === "file"}
        <div class={styles.soundHead}>
          <span>
            Файл:
            <b>{effectiveDefaultSound.custom ? effectiveDefaultSound.name : "Не загружен"}</b>
            {#if effectiveDefaultSound.custom && effectiveDefaultSound.size_bytes}
              ({effectiveDefaultSound.format?.toUpperCase() || "AUDIO"} · {formatBytes(effectiveDefaultSound.size_bytes)})
            {/if}
          </span>
        </div>
        <input type="file" bind:this={defaultFileInput}
          accept=".mp3,.wav,.ogg,.opus,audio/mpeg,audio/wav,audio/x-wav,audio/ogg,audio/opus"
          hidden onchange={onPickDefaultFile}>
        <div class="row">
          <button type="button" class="btn sm" disabled={busy} onclick={() => defaultFileInput?.click()}>
            {effectiveDefaultSound.custom ? "Заменить общую" : "Загрузить общую мелодию"}
          </button>
          {#if effectiveDefaultSound.custom}
            <button type="button" class="btn sm ghost" disabled={busy} onclick={testDefaultSound}>
              {testingId === "default" ? "Остановить" : "Проверить"}
            </button>
            <button type="button" class="btn sm ghost" disabled={busy} onclick={deleteDefaultSound}>Сбросить</button>
          {/if}
        </div>
      {:else if defaultMode === "link"}
        <div class="f">
          <label for="alarm-default-stream-url">Ссылка на трек или плейлист</label>
          <input id="alarm-default-stream-url" class={styles.urlInput} type="url"
            placeholder={streamPlaceholder(streamProviders)} bind:value={defaultStreamUrl}
            oninput={() => { defaultDirty = true; }}>
        </div>
        {#if effectiveDefaultSound.stream_url && effectiveDefaultSound.stream_available === false}
          <p class="note" style="color: var(--warn);">
            Плагин «{providerLabel(effectiveDefaultSound.stream_provider)}» сейчас выключен. При срабатывании включится стандартный сигнал будильника.
          </p>
        {/if}
        <div class="row">
          <button type="button" class="btn sm primary save"
            disabled={busy || !defaultStreamUrl.trim() || defaultStreamUrl.trim() === effectiveDefaultSound.stream_url}
            onclick={() => void saveDefaultStream()}>
            Сохранить ссылку
          </button>
          <button type="button" class="btn sm ghost" disabled={busy}
            onclick={() => void testStreamLink("/api/timers/alarm-sound/test", defaultStreamUrl, "default")}>
            {testingId === "default" ? "Остановить" : "Проверить"}
          </button>
          {#if effectiveDefaultSound.stream_url}
            <button type="button" class="btn sm ghost" disabled={busy} onclick={() => void clearDefaultStream()}>
              Убрать ссылку
            </button>
          {/if}
        </div>
        <p class="note">
          {#if streamProviders.length > 0}
            Доступно через плагины: {streamProvidersSummary(streamProviders)}. Если поток не запустится, будильник всё равно сработает со стандартным сигналом.
          {:else}
            Активные плагины YouTube и Яндекс Музыки сейчас не найдены. Если стримить не получится, будильник сработает со стандартным сигналом.
          {/if}
        </p>
      {:else}
        <p class="note">Встроенный сигнал колонки. Будет играть во всех будильниках без своей мелодии или ссылки.</p>
        <div class="row">
          {#if !effectiveDefaultSound.custom && !effectiveDefaultSound.stream_url}
            <button type="button" class="btn sm ghost" disabled={busy} onclick={testDefaultSound}>
              {testingId === "default" ? "Остановить" : "Проверить"}
            </button>
          {/if}
          {#if effectiveDefaultSound.custom || effectiveDefaultSound.stream_url}
            <button type="button" class="btn sm ghost" disabled={busy} onclick={deleteDefaultSound}>
              Вернуть стандартную
            </button>
          {/if}
        </div>
      {/if}

      <label class="sw">
        <input type="checkbox" checked={!!settings.alarm_button_only} disabled={pending.has("alarm_button_only")}
          onchange={(event) => saveToggle("alarm_button_only", event.currentTarget.checked,
            "Новые будильники по голосу будут выключаться только кнопкой",
            "Новые будильники по голосу можно отключать и кнопкой, и голосом")}>
        <span class="tr"></span>
        <span>Для новых будильников по голосу включать режим «Только кнопка»</span>
      </label>
    </div>
  </div>
</section>
