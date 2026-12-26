/* avmm operator console — dependency-free browser client for the avmm HTTP API. */
(() => {
  'use strict';

  const REFRESH_MS = 2000;
  const SCREENSHOT_MS = 1500;
  const PREREQ_REFRESH_MS = 60000;
  const MAX_NAME = 120;
  const GMS_NOTE_FALLBACK =
    'GMS APKs from a GApps bundle are installed as ordinary user apps (adb install-multiple -r -g). ' +
    'They do not get privileged permissions, GSF backing or Play Integrity, so Google services may be ' +
    'partially functional or fail. Fully working GMS requires a GMS-provisioned Cuttlefish image ' +
    '(partner/internal build) supplied via host_path/product_path.';
  const FALLBACK_GPU_MODES = [
    'auto',
    'custom',
    'gfxstream',
    'gfxstream_guest_angle',
    'gfxstream_guest_angle_host_lavapipe',
    'gfxstream_guest_angle_host_swiftshader',
    'venus',
    'guest_lavapipe',
    'guest_swiftshader',
    'none',
  ];
  const FALLBACK_DEFAULTS = { build: '', cpus: 2, memory_mb: 4096, gpu_mode: 'guest_swiftshader' };
  const TRANSPARENT_PIXEL =
    'data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7';

  const state = {
    config: null,
    prereqs: null,
    devices: [],
    selectedId: null,
    tab: 'details',
    frames: new Map(),
    displayError: null,
    busy: new Set(),
    apkFiles: [],
    gmsFiles: [],
    apkResult: new Map(),
    gmsResult: new Map(),
    apkError: new Map(),
    gmsError: new Map(),
    logs: [],
    refreshing: false,
  };

  // -------------------------------------------------------------------------
  // Small DOM / format helpers
  // -------------------------------------------------------------------------

  const $ = (id) => document.getElementById(id);
  const esc = (value) =>
    String(value === null || value === undefined ? '' : value).replace(/[&<>"']/g, (c) => ({
      '&': '&amp;',
      '<': '&lt;',
      '>': '&gt;',
      '"': '&quot;',
      "'": '&#39;',
    }[c]));

  function setHtmlIfChanged(el, sig, html) {
    if (!el || el._sig === sig) return;
    el._sig = sig;
    el.innerHTML = html;
  }

  function showError(id, message) {
    const el = $(id);
    if (!el) return;
    el.textContent = message;
    el.hidden = false;
  }

  function hideError(id) {
    const el = $(id);
    if (!el) return;
    el.textContent = '';
    el.hidden = true;
  }

  const ICON_ATTRS =
    'viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" ' +
    'stroke-linecap="round" stroke-linejoin="round" aria-hidden="true" focusable="false"';
  const ICONS = {
    check: `<svg ${ICON_ATTRS}><path d="M20 6 9 17l-5-5"/></svg>`,
    x: `<svg ${ICON_ATTRS}><path d="M6 6l12 12M18 6 6 18"/></svg>`,
    alert: `<svg ${ICON_ATTRS}><path d="M12 3.5 2.8 19.5h18.4z"/><path d="M12 9.5v4.5"/><circle cx="12" cy="16.8" r=".6" fill="currentColor" stroke="none"/></svg>`,
    info: `<svg ${ICON_ATTRS}><circle cx="12" cy="12" r="9"/><path d="M12 11v5"/><circle cx="12" cy="7.6" r=".6" fill="currentColor" stroke="none"/></svg>`,
    pause: `<svg ${ICON_ATTRS}><rect x="6" y="4.5" width="4" height="15" rx="1"/><rect x="14" y="4.5" width="4" height="15" rx="1"/></svg>`,
    play: `<svg ${ICON_ATTRS}><path d="M7 4.5 19.5 12 7 19.5z"/></svg>`,
    fork: `<svg ${ICON_ATTRS}><circle cx="6" cy="5" r="2.2"/><circle cx="18" cy="5" r="2.2"/><circle cx="6" cy="19" r="2.2"/><path d="M6 7.2v9.6"/><path d="M18 7.2a9 9 0 0 1-9 9"/></svg>`,
    trash: `<svg ${ICON_ATTRS}><path d="M4 7h16"/><path d="M9 7V4.5h6V7"/><path d="M6.5 7 7.5 20h9l1-13"/><path d="M10 11v5.5M14 11v5.5"/></svg>`,
    upload: `<svg ${ICON_ATTRS}><path d="M12 16V4"/><path d="m7 9 5-5 5 5"/><path d="M4 16v2.5A1.5 1.5 0 0 0 5.5 20h13a1.5 1.5 0 0 0 1.5-1.5V16"/></svg>`,
  };
  const icon = (name) => ICONS[name] || '';

  function deviceLabel(device) {
    if (!device) return 'Device';
    const name = typeof device.name === 'string' ? device.name.trim() : '';
    return name || `VM ${shortId(device.id)}`;
  }

  function shortId(id) {
    return String(id || '').slice(0, 8);
  }

  function stateLabel(value) {
    switch (value) {
      case 'running':
        return 'Running';
      case 'paused':
        return 'Paused';
      case 'creating':
        return 'Creating';
      case 'failed':
        return 'Failed';
      default:
        return 'No device';
    }
  }

  function formatGiB(mb) {
    const n = Number(mb);
    if (!Number.isFinite(n)) return '—';
    const gib = n / 1024;
    return `${Number.isInteger(gib) ? gib : gib.toFixed(1)} GiB`;
  }

  function formatBytes(n) {
    const value = Number(n);
    if (!Number.isFinite(value) || value < 0) return '—';
    if (value < 1024) return `${value} B`;
    if (value < 1024 * 1024) return `${(value / 1024).toFixed(1)} KiB`;
    if (value < 1024 * 1024 * 1024) return `${(value / (1024 * 1024)).toFixed(1)} MiB`;
    return `${(value / (1024 * 1024 * 1024)).toFixed(2)} GiB`;
  }

  function formatClock(value) {
    const date = value instanceof Date ? value : new Date(value);
    if (Number.isNaN(date.getTime())) return '';
    const pad = (x) => String(x).padStart(2, '0');
    return `${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(date.getSeconds())}`;
  }

  function formatDateTime(value) {
    if (!value) return '—';
    const date = new Date(value);
    if (Number.isNaN(date.getTime())) return String(value);
    try {
      return date.toLocaleString(undefined, {
        year: 'numeric',
        month: 'short',
        day: 'numeric',
        hour: '2-digit',
        minute: '2-digit',
        second: '2-digit',
      });
    } catch (_) {
      return date.toISOString();
    }
  }

  function formatDuration(ms) {
    if (ms === null || ms === undefined) return '—';
    const value = Number(ms);
    if (!Number.isFinite(value)) return '—';
    if (value < 1000) return `${Math.round(value)} ms`;
    const seconds = value / 1000;
    if (seconds < 60) return `${seconds.toFixed(1)} s`;
    const minutes = Math.floor(seconds / 60);
    const rest = Math.round(seconds - minutes * 60);
    return `${minutes} min ${rest} s`;
  }

  function selectedDevice() {
    return state.devices.find((d) => d.id === state.selectedId) || null;
  }

  function sourceName(id) {
    const found = state.devices.find((d) => d.id === id);
    return found ? deviceLabel(found) : `VM ${shortId(id)}`;
  }

  const busyKey = (id, action) => `${id}:${action}`;
  const isBusy = (id, action) => state.busy.has(busyKey(id, action));
  function setBusy(id, action, on) {
    if (on) state.busy.add(busyKey(id, action));
    else state.busy.delete(busyKey(id, action));
  }

  // -------------------------------------------------------------------------
  // API client
  // -------------------------------------------------------------------------

  class ApiFailure extends Error {
    constructor(message, opts = {}) {
      super(message);
      this.name = 'ApiFailure';
      this.status = opts.status || 0;
      this.code = opts.code || 'network_error';
      this.report = opts.report || null;
      this.deviceId = opts.deviceId || null;
    }
  }

  function updateApiPill(online) {
    const pill = $('api-pill');
    const label = $('api-label');
    if (!pill || !label) return;
    if (online === null) {
      pill.dataset.online = 'unknown';
      label.textContent = 'Connecting…';
      return;
    }
    pill.dataset.online = online ? 'true' : 'false';
    label.textContent = online ? 'API online' : 'API offline';
  }

  function reportMessage(data) {
    if (!data || typeof data !== 'object') return '';
    if (typeof data.error === 'string' && data.error) return data.error;
    if (data.error && typeof data.error === 'object' && typeof data.error.message === 'string') {
      return data.error.message;
    }
    return '';
  }

  async function apiRequest(path, options = {}) {
    const init = {
      method: options.method || 'GET',
      headers: { Accept: 'application/json', ...(options.headers || {}) },
      cache: 'no-store',
    };
    if (options.signal) init.signal = options.signal;
    if (options.json !== undefined) {
      init.headers['Content-Type'] = 'application/json';
      init.body = JSON.stringify(options.json);
    } else if (options.form !== undefined) {
      init.body = options.form;
    } else if (options.body !== undefined) {
      init.body = options.body;
    }

    let response;
    try {
      response = await fetch(path, init);
    } catch (err) {
      if (err && err.name === 'AbortError') throw err;
      updateApiPill(false);
      throw new ApiFailure('Cannot reach the avmm server. Is it still running?', {
        code: 'network_error',
      });
    }
    updateApiPill(true);

    const contentType = response.headers.get('content-type') || '';
    let data = null;
    if (contentType.includes('application/json')) {
      try {
        data = await response.json();
      } catch (_) {
        data = null;
      }
    }
    if (response.ok) return data;

    // APK and GMS install endpoints return their report body with either 200 or 502.
    const isApkReport =
      data && typeof data === 'object' && typeof data.all_ok === 'boolean' && Array.isArray(data.outcomes);
    const isGmsReport =
      data && typeof data === 'object' && typeof data.installed === 'boolean' && Array.isArray(data.outcomes);
    if (isApkReport || isGmsReport) {
      throw new ApiFailure(reportMessage(data) || `Install failed (HTTP ${response.status})`, {
        status: response.status,
        code: 'install_failed',
        report: data,
      });
    }

    const envelope = data && typeof data === 'object' && data.error && typeof data.error === 'object' ? data.error : null;
    throw new ApiFailure(
      (envelope && typeof envelope.message === 'string' && envelope.message) ||
        `Request failed (HTTP ${response.status})`,
      {
        status: response.status,
        code: (envelope && envelope.code) || 'http_error',
        deviceId: (envelope && envelope.device_id) || null,
      }
    );
  }

  // -------------------------------------------------------------------------
  // Config and prerequisites
  // -------------------------------------------------------------------------

  function serverDefaults() {
    const d = state.config && state.config.defaults ? state.config.defaults : {};
    return {
      build: typeof d.build === 'string' ? d.build : FALLBACK_DEFAULTS.build,
      cpus: Number.isFinite(d.cpus) ? d.cpus : FALLBACK_DEFAULTS.cpus,
      memory_mb: Number.isFinite(d.memory_mb) ? d.memory_mb : FALLBACK_DEFAULTS.memory_mb,
      gpu_mode: typeof d.gpu_mode === 'string' ? d.gpu_mode : FALLBACK_DEFAULTS.gpu_mode,
    };
  }

  function gpuModes() {
    if (state.config && Array.isArray(state.config.gpu_modes) && state.config.gpu_modes.length) {
      return state.config.gpu_modes.slice();
    }
    return FALLBACK_GPU_MODES.slice();
  }

  function populateGpuOptions(preferred) {
    const select = $('start-gpu');
    if (!select) return;
    const modes = gpuModes();
    const defaults = serverDefaults();
    const wanted = preferred || select.value || defaults.gpu_mode;
    select.innerHTML = modes.map((m) => `<option value="${esc(m)}">${esc(m)}</option>`).join('');
    if (modes.includes(wanted)) select.value = wanted;
    else if (modes.includes(defaults.gpu_mode)) select.value = defaults.gpu_mode;
    else select.value = modes[0] || '';
  }

  async function loadConfig() {
    try {
      state.config = await apiRequest('/v1/config');
    } catch (_) {
      state.config = null;
    }
    populateGpuOptions();
    renderInstallState();
  }

  async function loadPrereqs() {
    try {
      state.prereqs = await apiRequest('/v1/prereqs');
      renderPrereqs();
    } catch (err) {
      const label = $('host-label');
      const dot = $('host-dot');
      if (label) label.textContent = 'Host checks unavailable';
      if (dot) dot.dataset.ok = 'unknown';
      setHtmlIfChanged(
        $('host-body'),
        `error:${err.message}`,
        `<p class="empty-note">${esc(err.message)}</p>`
      );
    }
    updateStartPrereqWarning();
  }

  function renderPrereqs() {
    const report = state.prereqs;
    if (!report) return;
    const dot = $('host-dot');
    const label = $('host-label');
    if (dot) dot.dataset.ok = report.ready ? 'true' : 'false';
    if (label) label.textContent = report.ready ? 'Host ready' : 'Host issues';
    const stamp = $('host-refreshed');
    if (stamp) stamp.textContent = `Checked ${formatClock(new Date())}`;

    const checks = Array.isArray(report.checks) ? report.checks : [];
    const failedRequired = checks.filter((c) => !c.ok && c.required).length;
    const platform = report.platform || {};
    const checksHtml = checks
      .map(
        (c) => `<li class="check-item" data-ok="${c.ok ? 'true' : 'false'}">
          <span class="check-icon">${icon(c.ok ? 'check' : 'x')}</span>
          <div>
            <div class="check-name"><code>${esc(c.name)}</code>${c.required ? '' : '<span class="tag">optional</span>'}</div>
            <p>${esc(c.detail)}</p>
          </div>
        </li>`
      )
      .join('');
    const notes = Array.isArray(report.notes) ? report.notes : [];
    const html = `
      <div class="host-summary ${report.ready ? 'is-ok' : 'is-bad'}">
        <strong>${report.ready ? 'All required checks pass' : `${failedRequired} required check${failedRequired === 1 ? '' : 's'} failing`}</strong>
        <span>${esc(platform.os || 'unknown OS')} · ${esc(platform.arch || 'unknown arch')} · Cuttlefish needs Linux with /dev/kvm.</span>
      </div>
      <ul class="check-list">${checksHtml}</ul>
      <div class="host-notes">
        <p><span>cvd</span><code>${esc(platform.cvd_bin || 'cvd')}</code></p>
        <p><span>adb</span><code>${esc(platform.adb_bin || 'adb')}</code></p>
        <p><span>data dir</span><code>${esc(platform.data_dir || '—')}</code></p>
        <p><span>cvd home</span><code>${esc(platform.cvd_home || '—')}</code></p>
        <p><span>gms bundle</span>${platform.gms_bundle ? `<code>${esc(platform.gms_bundle)}</code>` : 'not configured'}</p>
      </div>
      ${notes.length ? `<ul class="host-notes-list">${notes.map((n) => `<li>${esc(n)}</li>`).join('')}</ul>` : ''}
    `;
    setHtmlIfChanged($('host-body'), html, html);
  }

  function updateStartPrereqWarning() {
    const box = $('start-prereq-warning');
    if (!box) return;
    const report = state.prereqs;
    if (!report || report.ready) {
      box.hidden = true;
      box.innerHTML = '';
      return;
    }
    const failing = (Array.isArray(report.checks) ? report.checks : []).filter((c) => !c.ok && c.required);
    box.hidden = false;
    box.innerHTML =
      `<strong>Host checks are failing on this machine.</strong> Provisioning will likely fail until these pass:` +
      `<ul>${failing.map((c) => `<li><code>${esc(c.name)}</code> — ${esc(c.detail)}</li>`).join('')}</ul>`;
  }

  // -------------------------------------------------------------------------
  // Device list, selection and polling
  // -------------------------------------------------------------------------

  function clearFrame(id) {
    const frame = state.frames.get(id);
    if (frame) {
      URL.revokeObjectURL(frame.url);
      state.frames.delete(id);
    }
  }

  function clearDeviceLocal(id) {
    clearFrame(id);
    state.apkResult.delete(id);
    state.gmsResult.delete(id);
    state.apkError.delete(id);
    state.gmsError.delete(id);
  }

  function resetFileLists() {
    state.apkFiles = [];
    state.gmsFiles = [];
    const apkInput = $('apk-input');
    const gmsInput = $('gms-input');
    if (apkInput) apkInput.value = '';
    if (gmsInput) gmsInput.value = '';
  }

  function preferredDevice() {
    return (
      state.devices.find((d) => d.state === 'running') ||
      state.devices.find((d) => d.state === 'paused') ||
      state.devices.find((d) => d.state === 'creating') ||
      state.devices[0] ||
      null
    );
  }

  function ensureSelection() {
    if (state.selectedId && state.devices.some((d) => d.id === state.selectedId)) return;
    const hadSelection = state.selectedId !== null;
    state.selectedId = null;
    state.displayError = null;
    if (hadSelection) resetFileLists();
    const pick = preferredDevice();
    if (pick) state.selectedId = pick.id;
  }

  function selectDevice(id) {
    if (!id || id === state.selectedId) return;
    if (!state.devices.some((d) => d.id === id)) return;
    state.selectedId = id;
    state.displayError = null;
    resetFileLists();
    renderAll();
  }

  function upsertDevice(record) {
    if (!record || !record.id) return;
    const idx = state.devices.findIndex((d) => d.id === record.id);
    if (idx >= 0) state.devices[idx] = record;
    else state.devices.push(record);
    if (record.state !== 'running' && record.state !== 'paused') clearFrame(record.id);
    renderAll();
  }

  function adoptNewDevice(record) {
    if (!record || !record.id) return;
    const idx = state.devices.findIndex((d) => d.id === record.id);
    if (idx >= 0) state.devices[idx] = record;
    else state.devices.push(record);
    if (record.state !== 'running' && record.state !== 'paused') clearFrame(record.id);
    state.selectedId = record.id;
    state.displayError = null;
    resetFileLists();
    renderAll();
  }

  function removeDeviceLocal(id) {
    clearDeviceLocal(id);
    state.devices = state.devices.filter((d) => d.id !== id);
    if (state.selectedId === id) {
      state.selectedId = null;
      state.displayError = null;
      resetFileLists();
      ensureSelection();
    }
    renderAll();
  }

  function applyDevices(list) {
    const previous = new Map(state.devices.map((d) => [d.id, d]));
    const nextIds = new Set(list.map((d) => d.id));
    for (const old of state.devices) {
      if (!nextIds.has(old.id)) clearDeviceLocal(old.id);
    }
    for (const next of list) {
      const old = previous.get(next.id);
      if (old && old.state !== next.state) {
        const label = deviceLabel(next);
        if (next.state === 'running' && old.state === 'creating') {
          logActivity(`${label} finished provisioning and is running`, 'success');
          toast(`${label} is running`, 'success');
        } else if (next.state === 'failed' && old.state !== 'failed') {
          const message = next.error || 'provisioning failed';
          logActivity(`${label} failed: ${message}`, 'error');
          toast(`${label} failed: ${message}`, 'error');
        }
      }
      if (next.state !== 'running' && next.state !== 'paused') clearFrame(next.id);
    }
    state.devices = list;
    ensureSelection();
    renderAll();
  }

  async function refreshDevices() {
    if (state.refreshing) return;
    state.refreshing = true;
    try {
      const data = await apiRequest('/v1/devices');
      applyDevices(data && Array.isArray(data.devices) ? data.devices : []);
    } catch (_) {
      // Keep the last known list; the API pill reflects reachability.
    } finally {
      state.refreshing = false;
    }
  }

  // -------------------------------------------------------------------------
  // Rail rendering
  // -------------------------------------------------------------------------

  function renderRail() {
    const list = $('device-list');
    const count = $('device-count');
    if (count) count.textContent = String(state.devices.length);
    if (!list) return;
    const sig = JSON.stringify([
      state.selectedId,
      state.devices.map((d) => [
        d.id,
        d.name || '',
        d.state,
        d.cpus,
        d.memory_mb,
        d.gpu_mode,
        d.forked_from || '',
        d.forked_from ? sourceName(d.forked_from) : '',
      ]),
    ]);
    if (list._sig === sig) return;

    const active = document.activeElement;
    const focusedId = active && active.classList && active.classList.contains('device-row') ? active.dataset.deviceId : null;
    const scrollTop = list.scrollTop;

    let html;
    if (!state.devices.length) {
      html =
        '<div class="rail-empty"><strong>No devices yet</strong>' +
        '<p>Start a Cuttlefish VM to fetch and boot the latest AOSP build through cvd.</p></div>';
    } else {
      html = state.devices
        .map((d) => {
          const selected = d.id === state.selectedId;
          const fork = d.forked_from
            ? `<span class="device-fork">${icon('fork')}<span>fork of ${esc(sourceName(d.forked_from))}</span></span>`
            : '';
          return `<button type="button" class="device-row" data-device-id="${esc(d.id)}" aria-current="${selected ? 'true' : 'false'}">
            <span class="device-row-top">
              <span class="device-name">${esc(deviceLabel(d))}</span>
              <span class="state-badge" data-state="${esc(d.state)}"><span class="state-dot"></span>${esc(stateLabel(d.state))}</span>
            </span>
            <span class="device-meta"><span>${esc(d.cpus)} vCPU</span><span aria-hidden="true">·</span><span>${esc(formatGiB(d.memory_mb))}</span><span aria-hidden="true">·</span><span>${esc(d.gpu_mode)}</span><span class="short-id">${esc(shortId(d.id))}</span></span>
            ${fork}
          </button>`;
        })
        .join('');
    }
    list._sig = sig;
    list.innerHTML = html;
    list.scrollTop = scrollTop;
    if (focusedId) {
      for (const row of list.querySelectorAll('.device-row')) {
        if (row.dataset.deviceId === focusedId) {
          row.focus({ preventScroll: true });
          break;
        }
      }
    }
  }

  // -------------------------------------------------------------------------
  // Stage rendering and live display
  // -------------------------------------------------------------------------

  function clearScreenImage(screen) {
    if (!screen) return;
    if (screen.dataset.frameUrl) {
      delete screen.dataset.frameUrl;
      screen.src = TRANSPARENT_PIXEL;
    }
    screen.classList.remove('is-live');
  }

  function overlaySpec(d, frame) {
    if (!d) return { sig: 'none', hidden: true, translucent: false, html: '' };
    const id = d.id;
    if (d.state === 'running') {
      if (state.displayError) {
        return {
          sig: `${id}|running|error|${state.displayError}|${frame ? 1 : 0}`,
          hidden: false,
          translucent: !!frame,
          html:
            `<span class="overlay-glyph">${icon('alert')}</span><strong>Display unavailable</strong>` +
            `<span>${esc(state.displayError)}</span><span>Retrying every ${SCREENSHOT_MS / 1000} s.</span>`,
        };
      }
      if (!frame) {
        return {
          sig: `${id}|running|waiting`,
          hidden: false,
          translucent: false,
          html:
            `<span class="spinner" aria-hidden="true"></span><strong>Waiting for display</strong>` +
            '<span>Device is running — capturing the first frame with adb screencap.</span>',
        };
      }
      return { sig: `${id}|running|live|${frame.url}`, hidden: true, translucent: false, html: '' };
    }
    if (d.state === 'paused') {
      return {
        sig: `${id}|paused|${frame ? 1 : 0}`,
        hidden: false,
        translucent: true,
        html:
          `<span class="overlay-glyph">${icon('pause')}</span><strong>Paused</strong>` +
          '<span>Guest is suspended. The display holds the last frame until you resume.</span>' +
          `<button type="button" class="btn btn-on-dark btn-small" data-action="resume">${icon('play')}Resume</button>`,
      };
    }
    if (d.state === 'creating') {
      return {
        sig: `${id}|creating`,
        hidden: false,
        translucent: false,
        html:
          `<span class="spinner" aria-hidden="true"></span><strong>Provisioning device</strong>` +
          '<span>Fetching or booting AOSP with cvd. First launch downloads multi-GB artifacts and can take several minutes.</span>',
      };
    }
    if (d.state === 'failed') {
      return {
        sig: `${id}|failed|${d.error || ''}`,
        hidden: false,
        translucent: false,
        html:
          `<span class="overlay-glyph">${icon('alert')}</span><strong>Provisioning failed</strong>` +
          `<span>${esc(d.error || 'The device did not reach boot_completed.')}</span>` +
          `<button type="button" class="btn btn-on-dark btn-small" data-action="delete">${icon('trash')}Delete device</button>`,
      };
    }
    return { sig: `${id}|${d.state}`, hidden: true, translucent: false, html: '' };
  }

  function renderStage() {
    const d = selectedDevice();
    const badge = $('stage-state');
    const badgeText = $('stage-state-text');
    const title = $('stage-title');
    const sub = $('stage-id');
    const toggle = $('action-toggle');
    const toggleLabel = $('action-toggle-label');
    const toggleIcon = $('action-toggle-icon');
    const forkBtn = $('action-fork');
    const delBtn = $('action-delete');
    const bay = $('bay');
    const empty = $('stage-empty');
    const shell = $('phone-shell');
    const screen = $('screen');
    const overlay = $('screen-overlay');
    const meta = $('bay-meta');
    const emptyTitle = $('empty-title');
    const emptyText = $('empty-text');
    const emptyStart = $('empty-start');
    if (!bay || !badge || !toggle || !toggleLabel || !toggleIcon || !empty || !shell || !overlay) return;

    if (!d) {
      bay.dataset.state = 'idle';
      badge.dataset.state = 'idle';
      badgeText.textContent = 'No device';
      title.textContent = state.devices.length ? 'Select a device' : 'No devices yet';
      sub.textContent = '';
      toggle.disabled = true;
      toggle.dataset.action = 'pause';
      toggleLabel.textContent = 'Pause';
      toggleIcon.innerHTML = icon('pause');
      toggle.title = 'Pause or resume the selected device';
      forkBtn.disabled = true;
      delBtn.disabled = true;
      empty.hidden = false;
      shell.hidden = true;
      overlay.hidden = true;
      overlay._sig = null;
      if (emptyTitle && emptyText && emptyStart) {
        if (state.devices.length) {
          emptyTitle.textContent = 'Select a device';
          emptyText.textContent = 'Choose a VM from the list to see its live display and controls.';
          emptyStart.hidden = true;
        } else {
          emptyTitle.textContent = 'No devices yet';
          emptyText.textContent =
            'Start a Cuttlefish VM to boot the latest AOSP build. The first launch fetches multi-GB artifacts with cvd.';
          emptyStart.hidden = false;
        }
      }
      clearScreenImage(screen);
      meta.textContent = 'Idle';
      return;
    }

    empty.hidden = true;
    shell.hidden = false;
    bay.dataset.state = d.state;
    badge.dataset.state = d.state;
    badgeText.textContent = stateLabel(d.state);
    title.textContent = deviceLabel(d);
    sub.textContent = `id ${shortId(d.id)}`;

    toggle.dataset.action = d.state === 'paused' ? 'resume' : 'pause';
    if (d.state === 'running') {
      toggleIcon.innerHTML = icon('pause');
      toggleLabel.textContent = isBusy(d.id, 'pause') ? 'Pausing…' : 'Pause';
      toggle.disabled = isBusy(d.id, 'pause');
      toggle.title = 'Suspend the guest with cvd suspend';
    } else if (d.state === 'paused') {
      toggleIcon.innerHTML = icon('play');
      toggleLabel.textContent = isBusy(d.id, 'resume') ? 'Resuming…' : 'Resume';
      toggle.disabled = isBusy(d.id, 'resume');
      toggle.title = 'Resume the guest with cvd resume';
    } else {
      toggleIcon.innerHTML = icon('pause');
      toggleLabel.textContent = d.state === 'creating' ? 'Starting…' : 'Pause';
      toggle.disabled = true;
      toggle.title = 'Only running devices can be paused';
    }
    forkBtn.disabled = !(d.state === 'running' || d.state === 'paused') || isBusy(d.id, 'fork');
    delBtn.disabled = isBusy(d.id, 'delete');

    const frame = state.frames.get(d.id) || null;
    if (frame) {
      if (screen.dataset.frameUrl !== frame.url) {
        screen.dataset.frameUrl = frame.url;
        screen.src = frame.url;
      }
      screen.classList.add('is-live');
      screen.alt = `Live Android display of ${deviceLabel(d)}`;
    } else {
      clearScreenImage(screen);
      screen.alt = `Android display of ${deviceLabel(d)}`;
    }

    const spec = overlaySpec(d, frame);
    if (overlay._sig !== spec.sig) {
      overlay._sig = spec.sig;
      overlay.hidden = spec.hidden;
      overlay.classList.toggle('is-translucent', !!spec.translucent);
      overlay.innerHTML = spec.html;
    }

    if (d.state === 'running') {
      const ts = frame ? formatClock(frame.at) : '';
      meta.textContent = ts ? `adb screencap · frame ${ts}` : `adb screencap · polling every ${SCREENSHOT_MS / 1000} s`;
    } else if (d.state === 'paused') {
      meta.textContent = frame ? 'paused · display holds last frame' : 'paused · no frame captured';
    } else if (d.state === 'creating') {
      meta.textContent = 'provisioning · display starts after boot';
    } else {
      meta.textContent = 'failed · no display';
    }
  }

  let shotTimer = null;
  let shotController = null;
  let shotToken = 0;
  let loopKey = '';

  function stopScreenshotLoop() {
    shotToken += 1;
    if (shotTimer !== null) {
      clearTimeout(shotTimer);
      shotTimer = null;
    }
    if (shotController) {
      shotController.abort();
      shotController = null;
    }
  }

  function syncScreenshotLoop() {
    const d = selectedDevice();
    const key = `${d ? `${d.id}:${d.state}` : 'none'}:${document.visibilityState}`;
    if (key === loopKey) return;
    loopKey = key;
    stopScreenshotLoop();
    if (!d || d.state !== 'running' || document.visibilityState === 'hidden') return;
    const token = shotToken;
    shotTimer = setTimeout(() => {
      shotTimer = null;
      screenshotTick(token);
    }, 0);
  }

  function scheduleShot(token, delay) {
    if (token !== shotToken) return;
    shotTimer = setTimeout(() => {
      shotTimer = null;
      screenshotTick(token);
    }, delay);
  }

  async function screenshotTick(token) {
    if (token !== shotToken) return;
    const d = selectedDevice();
    if (!d || d.state !== 'running') return;
    if (document.visibilityState === 'hidden') {
      scheduleShot(token, 1000);
      return;
    }
    const controller = new AbortController();
    shotController = controller;
    try {
      const res = await fetch(`/v1/devices/${encodeURIComponent(d.id)}/screenshot`, {
        signal: controller.signal,
        cache: 'no-store',
        headers: { Accept: 'image/png' },
      });
      if (token !== shotToken) return;
      if (res.ok) {
        const blob = await res.blob();
        if (token !== shotToken) return;
        const url = URL.createObjectURL(blob);
        const prev = state.frames.get(d.id);
        if (prev) URL.revokeObjectURL(prev.url);
        state.frames.set(d.id, { url, at: new Date() });
        state.displayError = null;
        renderStage();
      } else {
        let message = `HTTP ${res.status}`;
        try {
          const data = await res.json();
          if (data && data.error && data.error.message) message = data.error.message;
        } catch (_) {
          // Not a JSON error body.
        }
        if (res.status === 409 || res.status === 404) {
          loopKey = '';
          refreshDevices();
          return;
        }
        state.displayError = message;
        renderStage();
      }
    } catch (err) {
      if (err && err.name === 'AbortError') return;
      if (token !== shotToken) return;
      state.displayError = 'Screenshot request failed. Is the server still running?';
      renderStage();
    } finally {
      if (shotController === controller) shotController = null;
    }
    scheduleShot(token, SCREENSHOT_MS);
  }

  // -------------------------------------------------------------------------
  // Details panel
  // -------------------------------------------------------------------------

  function badgeHtml(stateValue) {
    return `<span class="state-badge" data-state="${esc(stateValue)}"><span class="state-dot"></span>${esc(stateLabel(stateValue))}</span>`;
  }

  function renderDetails() {
    const body = $('details-body');
    if (!body) return;
    const d = selectedDevice();
    if (!d) {
      setHtmlIfChanged(
        body,
        'none',
        '<div class="empty-note"><p>Select a device to inspect its record.</p></div>'
      );
      return;
    }
    const sourceExists = d.forked_from ? state.devices.some((x) => x.id === d.forked_from) : false;
    const sig = `${JSON.stringify(d)}|${sourceExists}|${d.forked_from ? sourceName(d.forked_from) : ''}`;
    if (body._sig === sig) return;
    body._sig = sig;

    const row = (label, valueHtml, mono = false) =>
      `<div class="kv-row"><dt>${esc(label)}</dt><dd${mono ? ' class="mono"' : ''}>${valueHtml}</dd></div>`;
    const dash = '—';
    const gms = d.gms;
    let gmsStatus = 'Not installed';
    if (gms) {
      if (gms.ready) gmsStatus = 'Ready (all expected packages found)';
      else if (gms.installed) {
        gmsStatus = `Installed, missing: ${(gms.missing_packages || []).join(', ') || 'expected packages'}`;
      } else gmsStatus = 'Install failed';
    }
    const timings = d.timings || {};
    const forkRow = d.forked_from
      ? row(
          'Forked from',
          sourceExists
            ? `<button type="button" class="link-btn" data-select-device="${esc(d.forked_from)}">${esc(sourceName(d.forked_from))}</button> <span class="stage-sub">${esc(shortId(d.forked_from))}</span>`
            : `${esc(sourceName(d.forked_from))} <span class="stage-sub">${esc(shortId(d.forked_from))}</span>`
        )
      : '';
    const errorBlock = d.error
      ? `<div class="form-error details-error">${icon('alert')}<span>${esc(d.error)}</span></div>`
      : '';
    body.innerHTML = `
      ${errorBlock}
      <h3 class="detail-heading">Device</h3>
      <dl class="kv">
        ${row('State', badgeHtml(d.state))}
        ${row('Name', d.name ? esc(d.name) : dash)}
        ${row('Device ID', esc(d.id), true)}
        ${row('Group', esc(d.group_name), true)}
        ${forkRow}
        ${row('Created', esc(formatDateTime(d.created_at)))}
        ${row('Ready at', esc(formatDateTime(d.ready_at)))}
        ${row('Updated', esc(formatDateTime(d.updated_at)))}
      </dl>
      <h3 class="detail-heading">Runtime</h3>
      <dl class="kv">
        ${row('Build', esc(d.build), true)}
        ${row('vCPUs', esc(d.cpus))}
        ${row('Memory', `${esc(d.memory_mb)} MiB <span class="hint">(${esc(formatGiB(d.memory_mb))})</span>`)}
        ${row('GPU mode', esc(d.gpu_mode), true)}
        ${row('Snapshot mode', d.snapshot_compatible ? 'Enabled (crosvm snapshot-compatible flags)' : 'Off')}
        ${row('ADB serial', d.adb_serial ? esc(d.adb_serial) : dash, true)}
        ${row('Host path', d.host_path ? esc(d.host_path) : dash, true)}
        ${row('Product path', d.product_path ? esc(d.product_path) : dash, true)}
        ${row('Artifacts dir', d.artifacts_dir ? esc(d.artifacts_dir) : 'Custom paths (no fetched artifacts)', true)}
        ${row('GMS bundle', d.gms_bundle ? esc(d.gms_bundle) : dash, true)}
        ${row('GMS status', esc(gmsStatus))}
      </dl>
      <h3 class="detail-heading">Timings</h3>
      <dl class="kv">
        ${row('Fetch', esc(formatDuration(timings.fetch_ms)))}
        ${row('Create', esc(formatDuration(timings.create_ms)))}
        ${row('Boot', esc(formatDuration(timings.boot_ms)))}
        ${row('Total', esc(formatDuration(timings.total_ms)))}
      </dl>
    `;
  }

  // -------------------------------------------------------------------------
  // Install panel
  // -------------------------------------------------------------------------

  function installBlockedReason(device) {
    if (!device) return 'Select a device first';
    if (device.state === 'paused') return 'Paused — resume to use adb';
    if (device.state === 'creating') return 'Still provisioning — available once running';
    if (device.state === 'failed') return 'Provisioning failed — delete and start a new device';
    if (device.state !== 'running') return 'Device is not running';
    return '';
  }

  function renderFileList(kind) {
    const isApk = kind === 'apk';
    const files = isApk ? state.apkFiles : state.gmsFiles;
    const list = isApk ? $('apk-file-list') : $('gms-file-list');
    if (!list) return;
    const sig = files.map((f) => `${f.name}:${f.size}:${f.lastModified}`).join('|');
    if (list._sig === sig) return;
    list._sig = sig;
    list.innerHTML = files
      .map(
        (f, index) => `<li class="file-row">
          <span class="file-name" title="${esc(f.name)}">${esc(f.name)}</span>
          <span class="file-size">${esc(formatBytes(f.size))}</span>
          <button type="button" class="file-remove" data-remove-kind="${kind}" data-remove-index="${index}" aria-label="Remove ${esc(f.name)}">${icon('x')}</button>
        </li>`
      )
      .join('');
  }

  function outcomesHtml(outcomes) {
    const list = Array.isArray(outcomes) ? outcomes : [];
    if (!list.length) return '';
    return `<ul class="outcomes">${list
      .map((o) => {
        const ok = !!(o && o.success);
        const files = o && Array.isArray(o.files) ? o.files : [];
        const output = o && typeof o.output === 'string' ? o.output.trim() : '';
        const method = o && o.method ? `<span class="method">${esc(o.method)}</span>` : '';
        return `<li class="outcome" data-ok="${ok ? 'true' : 'false'}">
          <div class="outcome-top">
            <span class="outcome-pkg">${esc((o && o.package) || 'unknown package')}</span>
            <span class="outcome-status">${icon(ok ? 'check' : 'x')}${ok ? 'Installed' : 'Failed'}</span>
          </div>
          <div class="outcome-sub">${method}<span class="outcome-files">${esc(files.join(', '))}</span></div>
          ${output ? `<pre class="outcome-output">${esc(output)}</pre>` : ''}
        </li>`;
      })
      .join('')}</ul>`;
  }

  function renderApkResult() {
    const box = $('apk-result');
    if (!box) return;
    const d = selectedDevice();
    if (!d) {
      setHtmlIfChanged(box, 'none', '');
      return;
    }
    const err = state.apkError.get(d.id) || '';
    const report = state.apkResult.get(d.id) || null;
    if (!err && !report) {
      setHtmlIfChanged(box, 'empty', '');
      return;
    }
    let html = '';
    if (err) html += `<div class="form-error">${esc(err)}</div>`;
    if (report) {
      const ok = !!report.all_ok;
      const outcomes = Array.isArray(report.outcomes) ? report.outcomes : [];
      const okCount = outcomes.filter((o) => o && o.success).length;
      const title = ok ? `Installed on ${deviceLabel(d)}` : 'Some installs failed';
      html += `<div class="result" data-tone="${ok ? 'ok' : 'bad'}">
        <div class="result-head">${icon(ok ? 'check' : 'alert')}<span>${esc(title)}</span></div>
        <div class="result-meta">${okCount} of ${outcomes.length} package${outcomes.length === 1 ? '' : 's'} succeeded · runtime permissions ${report.grant_permissions ? 'granted (-g)' : 'left to the app'}</div>
        ${report.error ? `<div class="result-error">${esc(report.error)}</div>` : ''}
        ${outcomesHtml(outcomes)}
      </div>`;
    }
    setHtmlIfChanged(box, `${d.id}|${JSON.stringify(report)}|${err}`, html);
  }

  function packageChips(expected, detected) {
    const list = Array.isArray(expected) ? expected : [];
    const found = new Set(Array.isArray(detected) ? detected : []);
    return list
      .map((p) => `<span class="pkg ${found.has(p) ? 'is-found' : 'is-missing'}">${esc(p)}</span>`)
      .join('');
  }

  function packageSection(expected, detected) {
    return `<div class="result-section"><h4>Expected packages</h4><div class="pkg-list">${packageChips(expected, detected)}</div></div>`;
  }

  function gmsInstallHtml(data) {
    const installed = !!data.installed;
    const ready = !!data.ready;
    const tone = ready ? 'ok' : installed ? 'warn' : 'bad';
    const title = ready ? 'GMS ready' : installed ? 'Installed, but expected packages are missing' : 'GMS install failed';
    const metaParts = [];
    if (data.source) metaParts.push(`Source: ${esc(data.source)}`);
    if (data.updated_at) metaParts.push(esc(formatDateTime(data.updated_at)));
    return `<div class="result" data-tone="${tone}">
      <div class="result-head">${icon(ready ? 'check' : installed ? 'info' : 'alert')}<span>${esc(title)}</span></div>
      ${metaParts.length ? `<div class="result-meta">${metaParts.join(' · ')}</div>` : ''}
      ${data.error ? `<div class="result-error">${esc(data.error)}</div>` : ''}
      ${packageSection(data.expected_packages, data.detected_packages)}
      ${outcomesHtml(data.outcomes)}
      <p class="note-box">${esc(data.note || GMS_NOTE_FALLBACK)}</p>
    </div>`;
  }

  function gmsLiveHtml(data) {
    const ready = !!data.ready;
    const expected = Array.isArray(data.expected_packages) ? data.expected_packages : [];
    const detected = Array.isArray(data.detected_packages) ? data.detected_packages : [];
    const stored = data.stored;
    const storedHtml = stored
      ? `<details class="stored-details"><summary>Last stored install (${stored.installed ? 'installed' : 'failed'}${stored.ready ? ', ready' : ''})</summary>
          ${stored.error ? `<div class="result-error">${esc(stored.error)}</div>` : ''}
          ${packageSection(stored.expected_packages, stored.detected_packages)}
          ${outcomesHtml(stored.outcomes)}
        </details>`
      : '<div class="result-meta">No bundle install has been recorded for this device yet.</div>';
    return `<div class="result" data-tone="${ready ? 'ok' : 'warn'}">
      <div class="result-head">${icon(ready ? 'check' : 'info')}<span>${esc(ready ? 'GMS ready (live check)' : 'GMS not ready (live check)')}</span></div>
      <div class="result-meta">${detected.length} of ${expected.length} expected packages detected · ${esc(data.total_packages_on_device)} packages on device</div>
      ${packageSection(expected, detected)}
      ${storedHtml}
      <p class="note-box">${esc(data.note || GMS_NOTE_FALLBACK)}</p>
    </div>`;
  }

  function renderGmsResult() {
    const box = $('gms-result');
    if (!box) return;
    const d = selectedDevice();
    if (!d) {
      setHtmlIfChanged(box, 'none', '');
      return;
    }
    const err = state.gmsError.get(d.id) || '';
    const view = state.gmsResult.get(d.id) || (d.gms ? { kind: 'install', data: d.gms } : null);
    let html = '';
    if (err) html += `<div class="form-error">${esc(err)}</div>`;
    if (view) html += view.kind === 'live' ? gmsLiveHtml(view.data) : gmsInstallHtml(view.data);
    else html += `<p class="note-box">${esc(GMS_NOTE_FALLBACK)}</p>`;
    setHtmlIfChanged(box, `${d.id}|${err}|${JSON.stringify(view)}`, html);
  }

  function renderInstallState() {
    const d = selectedDevice();
    const blocked = installBlockedReason(d);
    const running = !!d && d.state === 'running';
    const setText = (id, text) => {
      const el = $(id);
      if (el) el.textContent = text;
    };

    setText('apk-state-hint', !d ? 'No device selected' : running ? '' : blocked);
    const apkDrop = $('apk-drop');
    if (apkDrop) apkDrop.classList.toggle('is-disabled', !d);
    const apkInput = $('apk-input');
    if (apkInput) apkInput.disabled = !d;
    const apkGrant = $('apk-grant');
    if (apkGrant) apkGrant.disabled = !d;
    const apkBusy = !!d && isBusy(d.id, 'apk');
    const apkSubmit = $('apk-submit');
    if (apkSubmit) {
      apkSubmit.textContent = apkBusy ? 'Installing…' : 'Install APKs';
      apkSubmit.disabled = !running || apkBusy || state.apkFiles.length === 0;
    }
    const apkClear = $('apk-clear');
    if (apkClear) apkClear.hidden = state.apkFiles.length === 0 || apkBusy;

    setText('gms-state-hint', !d ? 'No device selected' : running ? '' : blocked);
    const gmsDrop = $('gms-drop');
    if (gmsDrop) gmsDrop.classList.toggle('is-disabled', !d);
    const gmsInput = $('gms-input');
    if (gmsInput) gmsInput.disabled = !d;
    const gmsBusy = !!d && isBusy(d.id, 'gms');
    const gmsUpload = $('gms-upload');
    if (gmsUpload) {
      gmsUpload.textContent = gmsBusy ? 'Installing…' : 'Install uploaded bundle';
      gmsUpload.disabled = !running || gmsBusy || state.gmsFiles.length === 0;
    }
    const gmsClear = $('gms-clear');
    if (gmsClear) gmsClear.hidden = state.gmsFiles.length === 0 || gmsBusy;
    const configured = !!(state.config && state.config.gms_bundle_configured);
    const gmsDefault = $('gms-default');
    if (gmsDefault) {
      gmsDefault.disabled = !running || gmsBusy || !configured;
      gmsDefault.title = configured
        ? 'Install the server --gms-bundle default'
        : 'No --gms-bundle configured on the server';
    }
    setText(
      'gms-default-hint',
      configured
        ? 'A server default bundle is configured with --gms-bundle.'
        : 'No server default configured. Start avmm with --gms-bundle, or upload a bundle above.'
    );
    const checkBusy = !!d && isBusy(d.id, 'gms-check');
    const gmsCheck = $('gms-check');
    if (gmsCheck) gmsCheck.disabled = !running || checkBusy || gmsBusy;
    setText(
      'gms-check-hint',
      running ? 'Runs adb shell pm list packages on the device' : 'Available when the device is running'
    );

    renderFileList('apk');
    renderFileList('gms');
    renderApkResult();
    renderGmsResult();
  }

  // -------------------------------------------------------------------------
  // Activity and toasts
  // -------------------------------------------------------------------------

  function logActivity(message, tone = 'info') {
    state.logs.unshift({ at: new Date(), message, tone });
    if (state.logs.length > 100) state.logs.length = 100;
    if (state.tab === 'activity') renderActivity();
  }

  function renderActivity() {
    const list = $('activity-list');
    if (!list) return;
    const clearBtn = $('clear-activity');
    if (clearBtn) clearBtn.disabled = state.logs.length === 0;
    if (!state.logs.length) {
      setHtmlIfChanged(
        list,
        'empty',
        '<li class="activity-empty">No activity yet. Start, pause, fork or install something and it will show up here.</li>'
      );
      return;
    }
    const sig = state.logs.map((e) => `${e.at.getTime()}|${e.tone}|${e.message}`).join('\n');
    const html = state.logs
      .map(
        (entry) =>
          `<li class="activity-item" data-tone="${esc(entry.tone)}"><span class="activity-time">${esc(formatClock(entry.at))}</span><span class="activity-text">${esc(entry.message)}</span></li>`
      )
      .join('');
    setHtmlIfChanged(list, sig, html);
  }

  function toast(message, tone = 'info') {
    const box = $('toasts');
    if (!box) return;
    const el = document.createElement('div');
    el.className = 'toast';
    el.dataset.tone = tone;
    el.setAttribute('role', tone === 'error' ? 'alert' : 'status');
    const iconName = tone === 'success' ? 'check' : tone === 'error' ? 'alert' : 'info';
    el.innerHTML = `${icon(iconName)}<span class="toast-text">${esc(message)}</span><button type="button" class="toast-close" aria-label="Dismiss notification">${icon('x')}</button>`;
    const remove = () => {
      if (el.isConnected) el.remove();
    };
    const close = el.querySelector('.toast-close');
    if (close) close.addEventListener('click', remove);
    box.appendChild(el);
    while (box.children.length > 3) {
      if (box.firstElementChild) box.firstElementChild.remove();
      else break;
    }
    setTimeout(remove, tone === 'error' ? 8000 : 5000);
  }

  function renderInspector() {
    renderDetails();
    renderInstallState();
    if (state.tab === 'activity') renderActivity();
  }

  function renderAll() {
    renderRail();
    renderStage();
    renderInspector();
    syncScreenshotLoop();
  }

  // -------------------------------------------------------------------------
  // Device actions: pause / resume
  // -------------------------------------------------------------------------

  async function handleToggle() {
    const d = selectedDevice();
    if (!d || (d.state !== 'running' && d.state !== 'paused')) return;
    const action = d.state === 'paused' ? 'resume' : 'pause';
    if (isBusy(d.id, action)) return;
    const label = deviceLabel(d);
    setBusy(d.id, action, true);
    renderAll();
    try {
      const url =
        action === 'pause'
          ? `/v1/devices/${encodeURIComponent(d.id)}/pause`
          : `/v1/devices/${encodeURIComponent(d.id)}/resume`;
      const record = await apiRequest(url, { method: 'POST' });
      upsertDevice(record);
      const nextLabel = deviceLabel(record);
      if (action === 'pause') {
        logActivity(`${nextLabel} paused`, 'success');
        toast(`${nextLabel} paused`, 'success');
      } else {
        logActivity(`${nextLabel} resumed`, 'success');
        toast(`${nextLabel} resumed`, 'success');
      }
    } catch (err) {
      logActivity(`Failed to ${action} ${label}: ${err.message}`, 'error');
      toast(`Failed to ${action} ${label}: ${err.message}`, 'error');
      await refreshDevices();
    } finally {
      setBusy(d.id, action, false);
      renderAll();
    }
  }

  // -------------------------------------------------------------------------
  // Start dialog
  // -------------------------------------------------------------------------

  function openStartDialog() {
    const defaults = serverDefaults();
    populateGpuOptions(defaults.gpu_mode);
    $('start-name').value = '';
    $('start-build').value = defaults.build || '';
    $('start-cpus').value = String(defaults.cpus);
    $('start-memory').value = String(defaults.memory_mb);
    const gpu = $('start-gpu');
    if (gpu) {
      gpu.disabled = false;
      delete gpu.dataset.prev;
      if (gpuModes().includes(defaults.gpu_mode)) gpu.value = defaults.gpu_mode;
    }
    $('start-snapshot').checked = false;
    $('start-host').value = '';
    $('start-product').value = '';
    $('start-gms').value = '';
    $('start-refresh').checked = false;
    const details = $('start-form').querySelector('details.advanced');
    if (details) details.open = false;
    hideError('start-error');
    updateStartPrereqWarning();
    const submit = $('start-submit');
    if (submit) {
      submit.disabled = false;
      submit.textContent = 'Start VM';
    }
    $('start-dialog').showModal();
    $('start-name').focus();
  }

  function syncSnapshotConstraint() {
    const snap = $('start-snapshot');
    const gpu = $('start-gpu');
    if (!snap || !gpu) return;
    if (snap.checked) {
      if (gpu.value !== 'guest_swiftshader') {
        gpu.dataset.prev = gpu.value;
        const has = Array.from(gpu.options).some((o) => o.value === 'guest_swiftshader');
        if (has) gpu.value = 'guest_swiftshader';
      }
      gpu.disabled = true;
    } else {
      gpu.disabled = false;
      if (gpu.dataset.prev && Array.from(gpu.options).some((o) => o.value === gpu.dataset.prev)) {
        gpu.value = gpu.dataset.prev;
      }
      delete gpu.dataset.prev;
    }
  }

  async function submitStart(event) {
    event.preventDefault();
    const submit = $('start-submit');
    if (!submit || submit.disabled) return;
    hideError('start-error');

    const name = $('start-name').value.trim();
    const build = $('start-build').value.trim();
    const cpusRaw = $('start-cpus').value.trim();
    const memoryRaw = $('start-memory').value.trim();
    const snapshot = $('start-snapshot').checked;
    const gpu = snapshot ? 'guest_swiftshader' : $('start-gpu').value;
    const hostPath = $('start-host').value.trim();
    const productPath = $('start-product').value.trim();
    const gmsBundle = $('start-gms').value.trim();
    const refresh = $('start-refresh').checked;

    if (name.length > MAX_NAME) {
      showError('start-error', `Name must be at most ${MAX_NAME} characters.`);
      return;
    }
    if (!build) {
      showError('start-error', 'Build is required, in the form <branch>/<target>.');
      return;
    }
    if (
      !/^[A-Za-z0-9._-]+\/[A-Za-z0-9._-]+$/.test(build) ||
      build.split('/').some((part) => part.startsWith('-') || part.includes('..'))
    ) {
      showError(
        'start-error',
        'Build must look like <branch>/<target> using letters, digits, dots, underscores or dashes.'
      );
      return;
    }
    const cpus = Number(cpusRaw);
    if (!cpusRaw || !Number.isInteger(cpus) || cpus < 1 || cpus > 64) {
      showError('start-error', 'vCPUs must be a whole number between 1 and 64.');
      return;
    }
    const memory = Number(memoryRaw);
    if (!memoryRaw || !Number.isInteger(memory) || memory < 256 || memory > 262144) {
      showError('start-error', 'Memory must be a whole number between 256 and 262144 MiB.');
      return;
    }
    if (!gpu) {
      showError('start-error', 'Choose a GPU mode.');
      return;
    }
    if (!snapshot && !gpuModes().includes(gpu)) {
      showError('start-error', `Unknown GPU mode '${gpu}'.`);
      return;
    }
    if (productPath && !hostPath) {
      showError('start-error', 'Product path requires a host path.');
      return;
    }
    if (hostPath.length > 4096 || productPath.length > 4096 || gmsBundle.length > 4096) {
      showError('start-error', 'Server paths are too long.');
      return;
    }

    const payload = {
      wait: false,
      build,
      cpus,
      memory_mb: memory,
      gpu_mode: gpu,
      snapshot_compatible: snapshot,
    };
    if (name) payload.name = name;
    if (hostPath) payload.host_path = hostPath;
    if (productPath) payload.product_path = productPath;
    if (gmsBundle) payload.gms_bundle = gmsBundle;
    if (refresh) payload.refresh = true;

    submit.disabled = true;
    submit.textContent = 'Starting…';
    try {
      const record = await apiRequest('/v1/devices', { method: 'POST', json: payload });
      const dialog = $('start-dialog');
      if (dialog.open) dialog.close();
      adoptNewDevice(record);
      const label = deviceLabel(record);
      const specs = `${record.cpus} vCPU · ${formatGiB(record.memory_mb)} · ${record.gpu_mode}${record.snapshot_compatible ? ' · snapshot-compatible' : ''}`;
      logActivity(`Started ${label} (${record.build}; ${specs})`, 'success');
      toast(`Provisioning ${label} in the background`, 'success');
    } catch (err) {
      if (err.deviceId) {
        await refreshDevices();
        const existing = state.devices.find((x) => x.id === err.deviceId);
        if (existing) {
          const dialog = $('start-dialog');
          if (dialog.open) dialog.close();
          selectDevice(existing.id);
          logActivity(`Failed to start ${deviceLabel(existing)}: ${err.message}`, 'error');
          toast(`Failed to start ${deviceLabel(existing)}: ${err.message}`, 'error');
        } else {
          showError('start-error', err.message);
        }
      } else {
        showError('start-error', err.message);
      }
    } finally {
      submit.disabled = false;
      submit.textContent = 'Start VM';
    }
  }

  // -------------------------------------------------------------------------
  // Fork dialog
  // -------------------------------------------------------------------------

  let forkSourceId = null;

  function openForkDialog() {
    const d = selectedDevice();
    if (!d || !(d.state === 'running' || d.state === 'paused')) return;
    forkSourceId = d.id;
    const label = deviceLabel(d);
    $('fork-source').innerHTML =
      `Source: <strong>${esc(label)}</strong> <code>${esc(shortId(d.id))}</code> · ${esc(d.cpus)} vCPU · ` +
      `${esc(formatGiB(d.memory_mb))} · ${esc(d.gpu_mode)}${d.snapshot_compatible ? ' · snapshot-compatible' : ''}`;
    const nameInput = $('fork-name');
    nameInput.value = '';
    nameInput.placeholder = `${label} fork`.slice(0, MAX_NAME);
    hideError('fork-error');
    const submit = $('fork-submit');
    if (submit) {
      submit.disabled = false;
      submit.textContent = 'Fork VM';
    }
    $('fork-dialog').showModal();
    nameInput.focus();
  }

  async function submitFork(event) {
    event.preventDefault();
    if (!forkSourceId) return;
    const submit = $('fork-submit');
    if (!submit || submit.disabled) return;
    const name = $('fork-name').value.trim();
    if (name.length > MAX_NAME) {
      showError('fork-error', `Name must be at most ${MAX_NAME} characters.`);
      return;
    }
    hideError('fork-error');
    const sourceId = forkSourceId;
    const sourceLabel = sourceName(sourceId);
    const payload = { wait: false };
    if (name) payload.name = name;

    submit.disabled = true;
    submit.textContent = 'Forking…';
    try {
      const record = await apiRequest(`/v1/devices/${encodeURIComponent(sourceId)}/fork`, {
        method: 'POST',
        json: payload,
      });
      const dialog = $('fork-dialog');
      if (dialog.open) dialog.close();
      adoptNewDevice(record);
      const label = deviceLabel(record);
      logActivity(`Forked ${label} from ${sourceLabel} (cold clone; boots fresh)`, 'success');
      toast(`Forking ${label} as a fresh VM`, 'success');
    } catch (err) {
      showError('fork-error', err.message);
      if (err.status === 404 || err.status === 409) refreshDevices();
    } finally {
      submit.disabled = false;
      submit.textContent = 'Fork VM';
    }
  }

  // -------------------------------------------------------------------------
  // Delete dialog
  // -------------------------------------------------------------------------

  let deleteTargetId = null;

  function openDeleteDialog(id) {
    const explicit = id ? state.devices.find((x) => x.id === id) : null;
    const d = explicit || selectedDevice();
    if (!d) return;
    deleteTargetId = d.id;
    $('delete-name').textContent = deviceLabel(d);
    $('delete-detail').innerHTML = d.group_created
      ? `Stops and removes Cuttlefish group <code>${esc(d.group_name)}</code> with <code>cvd</code>, then deletes the record from <code>state.json</code>. This cannot be undone.`
      : 'Deletes the device record from <code>state.json</code>. No Cuttlefish group was created for it. This cannot be undone.';
    hideError('delete-error');
    const submit = $('delete-confirm');
    if (submit) {
      submit.disabled = false;
      submit.textContent = 'Delete VM';
    }
    $('delete-dialog').showModal();
    const cancel = $('delete-cancel');
    if (cancel) cancel.focus();
  }

  async function submitDelete(event) {
    event.preventDefault();
    const d = state.devices.find((x) => x.id === deleteTargetId);
    if (!d) {
      const dialog = $('delete-dialog');
      if (dialog.open) dialog.close();
      return;
    }
    const submit = $('delete-confirm');
    if (!submit || submit.disabled) return;
    const label = deviceLabel(d);
    hideError('delete-error');
    submit.disabled = true;
    submit.textContent = 'Deleting…';
    setBusy(d.id, 'delete', true);
    renderAll();
    try {
      const report = await apiRequest(`/v1/devices/${encodeURIComponent(d.id)}`, { method: 'DELETE' });
      const dialog = $('delete-dialog');
      if (dialog.open) dialog.close();
      removeDeviceLocal(d.id);
      logActivity(`Deleted ${label}`, 'success');
      toast(`Deleted ${label}`, 'success');
      const warnings = report && Array.isArray(report.warnings) ? report.warnings : [];
      if (warnings.length) {
        const text = warnings.join('; ');
        logActivity(`Cleanup warnings for ${label}: ${text}`, 'error');
        toast(`Deleted ${label} with cleanup warnings: ${text}`, 'error');
      }
    } catch (err) {
      if (err.status === 404) {
        const dialog = $('delete-dialog');
        if (dialog.open) dialog.close();
        removeDeviceLocal(d.id);
        logActivity(`${label} was already gone; removed from the console`, 'info');
        toast(`${label} was already gone; removed from the console`, 'info');
      } else {
        showError('delete-error', err.message);
        logActivity(`Failed to delete ${label}: ${err.message}`, 'error');
      }
    } finally {
      setBusy(d.id, 'delete', false);
      submit.disabled = false;
      submit.textContent = 'Delete VM';
      renderAll();
    }
  }

  // -------------------------------------------------------------------------
  // File staging for APK / GMS uploads
  // -------------------------------------------------------------------------

  function fileKey(file) {
    return `${file.name}:${file.size}:${file.lastModified}`;
  }

  function addFiles(kind, fileList) {
    const isApk = kind === 'apk';
    const list = isApk ? state.apkFiles : state.gmsFiles;
    const allowed = isApk ? /\.apk$/i : /\.(zip|apk)$/i;
    const incoming = Array.from(fileList || []);
    const accepted = incoming.filter((f) => allowed.test(f.name));
    const rejected = incoming.length - accepted.length;
    if (rejected > 0) {
      toast(
        `${rejected} file${rejected === 1 ? '' : 's'} skipped: only ${isApk ? '.apk' : '.zip and .apk'} files are accepted.`,
        'error'
      );
    }
    if (!accepted.length) return;
    const seen = new Set(list.map(fileKey));
    let added = 0;
    for (const f of accepted) {
      const key = fileKey(f);
      if (seen.has(key)) continue;
      seen.add(key);
      list.push(f);
      added += 1;
    }
    if (added) {
      renderFileList(kind);
      renderInstallState();
    }
  }

  function removeFile(kind, index) {
    const list = kind === 'apk' ? state.apkFiles : state.gmsFiles;
    if (!Number.isInteger(index) || index < 0 || index >= list.length) return;
    list.splice(index, 1);
    renderFileList(kind);
    renderInstallState();
  }

  function bindDropzone(zoneId, inputId, kind) {
    const zone = $(zoneId);
    const input = $(inputId);
    if (!zone || !input) return;
    input.addEventListener('change', () => {
      addFiles(kind, input.files);
      input.value = '';
    });
    ['dragenter', 'dragover'].forEach((evt) => {
      zone.addEventListener(evt, (e) => {
        e.preventDefault();
        e.stopPropagation();
        if (input.disabled) return;
        zone.classList.add('is-dragover');
      });
    });
    zone.addEventListener('dragleave', (e) => {
      e.preventDefault();
      zone.classList.remove('is-dragover');
    });
    zone.addEventListener('drop', (e) => {
      e.preventDefault();
      e.stopPropagation();
      zone.classList.remove('is-dragover');
      if (input.disabled) return;
      addFiles(kind, e.dataTransfer ? e.dataTransfer.files : null);
    });
  }

  function wireFileRemoval(listId) {
    const list = $(listId);
    if (!list) return;
    list.addEventListener('click', (e) => {
      const btn = e.target.closest ? e.target.closest('[data-remove-kind]') : null;
      if (!btn) return;
      removeFile(btn.dataset.removeKind, Number(btn.dataset.removeIndex));
    });
  }

  // -------------------------------------------------------------------------
  // APK sideload
  // -------------------------------------------------------------------------

  async function submitApks() {
    const d = selectedDevice();
    if (!d) return;
    if (d.state !== 'running') {
      toast(installBlockedReason(d) || 'Device is not running.', 'error');
      return;
    }
    if (!state.apkFiles.length) {
      toast('Choose at least one .apk file to install.', 'error');
      return;
    }
    if (isBusy(d.id, 'apk')) return;
    setBusy(d.id, 'apk', true);
    state.apkError.delete(d.id);
    state.apkResult.delete(d.id);
    renderInstallState();
    const form = new FormData();
    form.append('grant_permissions', $('apk-grant').checked ? 'true' : 'false');
    for (const file of state.apkFiles) form.append('file', file, file.name);
    try {
      const report = await apiRequest(`/v1/devices/${encodeURIComponent(d.id)}/apk`, { method: 'POST', form });
      handleApkReport(d, report);
    } catch (err) {
      if (err.report && typeof err.report.all_ok === 'boolean') {
        handleApkReport(d, err.report);
      } else {
        state.apkError.set(d.id, err.message);
        logActivity(`APK install on ${deviceLabel(d)} failed: ${err.message}`, 'error');
      }
    } finally {
      setBusy(d.id, 'apk', false);
      renderInstallState();
    }
  }

  function handleApkReport(device, report) {
    state.apkResult.set(device.id, report);
    const outcomes = Array.isArray(report.outcomes) ? report.outcomes : [];
    const okCount = outcomes.filter((o) => o && o.success).length;
    const label = deviceLabel(device);
    if (report.all_ok) {
      logActivity(`Installed ${okCount} package${okCount === 1 ? '' : 's'} on ${label}`, 'success');
      toast(`Installed ${okCount} package${okCount === 1 ? '' : 's'} on ${label}`, 'success');
      state.apkFiles = [];
      const input = $('apk-input');
      if (input) input.value = '';
      renderFileList('apk');
    } else {
      const total = outcomes.length;
      const detail = report.error || `${total - okCount} of ${total} install${total === 1 ? '' : 's'} failed`;
      logActivity(`APK install on ${label} had failures: ${detail}`, 'error');
      toast(`APK install on ${label} failed: ${detail}`, 'error');
    }
  }

  // -------------------------------------------------------------------------
  // GMS bundle installs and readiness
  // -------------------------------------------------------------------------

  async function submitGmsUpload() {
    const d = selectedDevice();
    if (!d) return;
    if (d.state !== 'running') {
      toast(installBlockedReason(d) || 'Device is not running.', 'error');
      return;
    }
    if (!state.gmsFiles.length) {
      toast('Choose a .zip or .apk bundle to install.', 'error');
      return;
    }
    if (isBusy(d.id, 'gms')) return;
    setBusy(d.id, 'gms', true);
    state.gmsError.delete(d.id);
    state.gmsResult.delete(d.id);
    renderInstallState();
    const form = new FormData();
    for (const file of state.gmsFiles) form.append('file', file, file.name);
    try {
      const data = await apiRequest(`/v1/devices/${encodeURIComponent(d.id)}/gms`, { method: 'POST', form });
      handleGmsInstall(d, data);
      state.gmsFiles = [];
      const input = $('gms-input');
      if (input) input.value = '';
      renderFileList('gms');
    } catch (err) {
      if (err.report && typeof err.report.installed === 'boolean') {
        handleGmsInstall(d, err.report);
      } else {
        state.gmsError.set(d.id, err.message);
        logActivity(`GMS install on ${deviceLabel(d)} failed: ${err.message}`, 'error');
      }
    } finally {
      setBusy(d.id, 'gms', false);
      renderInstallState();
    }
  }

  async function submitGmsDefault() {
    const d = selectedDevice();
    if (!d) return;
    if (d.state !== 'running') {
      toast(installBlockedReason(d) || 'Device is not running.', 'error');
      return;
    }
    if (isBusy(d.id, 'gms')) return;
    setBusy(d.id, 'gms', true);
    state.gmsError.delete(d.id);
    state.gmsResult.delete(d.id);
    renderInstallState();
    try {
      const data = await apiRequest(`/v1/devices/${encodeURIComponent(d.id)}/gms`, { method: 'POST' });
      handleGmsInstall(d, data);
    } catch (err) {
      if (err.report && typeof err.report.installed === 'boolean') {
        handleGmsInstall(d, err.report);
      } else {
        state.gmsError.set(d.id, err.message);
        logActivity(`GMS install on ${deviceLabel(d)} failed: ${err.message}`, 'error');
      }
    } finally {
      setBusy(d.id, 'gms', false);
      renderInstallState();
    }
  }

  function handleGmsInstall(device, data) {
    state.gmsResult.set(device.id, { kind: 'install', data });
    const label = deviceLabel(device);
    const outcomes = Array.isArray(data.outcomes) ? data.outcomes : [];
    const okCount = outcomes.filter((o) => o && o.success).length;
    if (data.installed && data.ready) {
      logActivity(`GMS bundle installed on ${label}: all expected packages detected`, 'success');
      toast(`GMS ready on ${label}`, 'success');
    } else if (data.installed) {
      const missing = Array.isArray(data.missing_packages) ? data.missing_packages : [];
      const text = missing.join(', ') || 'expected packages';
      logActivity(`GMS bundle installed on ${label}, missing: ${text}`, 'info');
      toast(`GMS installed on ${label}, but packages are missing: ${text}`, 'error');
    } else {
      const detail = data.error || `${outcomes.length - okCount} of ${outcomes.length} GMS installs failed`;
      logActivity(`GMS install on ${label} failed: ${detail}`, 'error');
      toast(`GMS install on ${label} failed: ${detail}`, 'error');
    }
    const idx = state.devices.findIndex((x) => x.id === device.id);
    if (idx >= 0) {
      state.devices[idx] = {
        ...state.devices[idx],
        gms: {
          installed: !!data.installed,
          ready: !!data.ready,
          source: data.source || null,
          updated_at: data.updated_at || new Date().toISOString(),
          expected_packages: data.expected_packages || [],
          detected_packages: data.detected_packages || [],
          missing_packages: data.missing_packages || [],
          outcomes: data.outcomes || [],
          error: data.error || null,
          note: data.note || GMS_NOTE_FALLBACK,
        },
      };
      renderDetails();
    }
    renderInstallState();
  }

  async function checkGmsLive() {
    const d = selectedDevice();
    if (!d) return;
    if (d.state !== 'running') {
      toast(installBlockedReason(d) || 'Device is not running.', 'error');
      return;
    }
    if (isBusy(d.id, 'gms-check')) return;
    setBusy(d.id, 'gms-check', true);
    state.gmsError.delete(d.id);
    renderInstallState();
    try {
      const data = await apiRequest(`/v1/devices/${encodeURIComponent(d.id)}/gms`);
      state.gmsResult.set(d.id, { kind: 'live', data });
      logActivity(
        `Checked GMS readiness on ${deviceLabel(d)}: ${data.ready ? 'ready' : 'not ready'}`,
        data.ready ? 'success' : 'info'
      );
      if (data.ready) toast(`GMS ready on ${deviceLabel(d)}`, 'success');
    } catch (err) {
      state.gmsError.set(d.id, err.message);
      logActivity(`GMS readiness check on ${deviceLabel(d)} failed: ${err.message}`, 'error');
      if (err.status === 409) refreshDevices();
    } finally {
      setBusy(d.id, 'gms-check', false);
      renderInstallState();
    }
  }

  // -------------------------------------------------------------------------
  // Tabs, host popover and event wiring
  // -------------------------------------------------------------------------

  function activateTab(name, focusTab = false) {
    const tabs = Array.from(document.querySelectorAll('[role="tab"]'));
    let chosen = null;
    for (const tab of tabs) {
      const selected = tab.id === `tab-${name}`;
      tab.setAttribute('aria-selected', selected ? 'true' : 'false');
      tab.tabIndex = selected ? 0 : -1;
      const panel = $(tab.getAttribute('aria-controls'));
      if (panel) panel.hidden = !selected;
      if (selected) chosen = tab;
    }
    if (!chosen) return;
    state.tab = name;
    if (focusTab) chosen.focus();
    if (name === 'activity') renderActivity();
    if (name === 'install') renderInstallState();
  }

  function wireTabs() {
    const tabs = Array.from(document.querySelectorAll('[role="tab"]'));
    tabs.forEach((tab, idx) => {
      tab.addEventListener('click', () => activateTab(tab.id.replace(/^tab-/, '')));
      tab.addEventListener('keydown', (e) => {
        let next = null;
        if (e.key === 'ArrowRight' || e.key === 'ArrowDown') next = tabs[(idx + 1) % tabs.length];
        else if (e.key === 'ArrowLeft' || e.key === 'ArrowUp') next = tabs[(idx - 1 + tabs.length) % tabs.length];
        else if (e.key === 'Home') next = tabs[0];
        else if (e.key === 'End') next = tabs[tabs.length - 1];
        else return;
        e.preventDefault();
        if (next) activateTab(next.id.replace(/^tab-/, ''), true);
      });
    });
  }

  function setHostPopover(open) {
    const button = $('host-button');
    const popover = $('host-popover');
    if (!button || !popover) return;
    button.setAttribute('aria-expanded', open ? 'true' : 'false');
    popover.hidden = !open;
  }

  function wireEvents() {
    $('open-start').addEventListener('click', openStartDialog);
    $('empty-start').addEventListener('click', openStartDialog);
    $('action-toggle').addEventListener('click', handleToggle);
    $('action-fork').addEventListener('click', openForkDialog);
    $('action-delete').addEventListener('click', () => openDeleteDialog());

    $('device-list').addEventListener('click', (e) => {
      const row = e.target.closest ? e.target.closest('.device-row') : null;
      if (row && row.dataset.deviceId) selectDevice(row.dataset.deviceId);
    });

    $('details-body').addEventListener('click', (e) => {
      const btn = e.target.closest ? e.target.closest('[data-select-device]') : null;
      if (btn && btn.dataset.selectDevice) selectDevice(btn.dataset.selectDevice);
    });

    $('screen-overlay').addEventListener('click', (e) => {
      const btn = e.target.closest ? e.target.closest('[data-action]') : null;
      if (!btn) return;
      if (btn.dataset.action === 'resume') {
        handleToggle();
      } else if (btn.dataset.action === 'delete') {
        const d = selectedDevice();
        if (d) openDeleteDialog(d.id);
      }
    });

    $('start-snapshot').addEventListener('change', syncSnapshotConstraint);
    $('start-form').addEventListener('submit', submitStart);
    $('fork-form').addEventListener('submit', submitFork);
    $('delete-form').addEventListener('submit', submitDelete);

    bindDropzone('apk-drop', 'apk-input', 'apk');
    bindDropzone('gms-drop', 'gms-input', 'gms');
    wireFileRemoval('apk-file-list');
    wireFileRemoval('gms-file-list');

    $('apk-submit').addEventListener('click', submitApks);
    $('apk-clear').addEventListener('click', () => {
      state.apkFiles = [];
      const input = $('apk-input');
      if (input) input.value = '';
      renderFileList('apk');
      renderInstallState();
    });
    $('gms-upload').addEventListener('click', submitGmsUpload);
    $('gms-default').addEventListener('click', submitGmsDefault);
    $('gms-clear').addEventListener('click', () => {
      state.gmsFiles = [];
      const input = $('gms-input');
      if (input) input.value = '';
      renderFileList('gms');
      renderInstallState();
    });
    $('gms-check').addEventListener('click', checkGmsLive);

    $('clear-activity').addEventListener('click', () => {
      state.logs = [];
      renderActivity();
    });

    wireTabs();

    const hostButton = $('host-button');
    hostButton.addEventListener('click', (e) => {
      e.stopPropagation();
      const popover = $('host-popover');
      const opening = popover.hidden;
      setHostPopover(opening);
      if (opening) {
        loadPrereqs();
        const refresh = $('host-refresh');
        if (refresh) refresh.focus();
      }
    });
    $('host-refresh').addEventListener('click', () => {
      loadPrereqs();
    });
    document.addEventListener('pointerdown', (e) => {
      const popover = $('host-popover');
      if (!popover || popover.hidden) return;
      if (popover.contains(e.target) || hostButton.contains(e.target)) return;
      setHostPopover(false);
    });
    document.addEventListener('keydown', (e) => {
      if (e.key !== 'Escape') return;
      const popover = $('host-popover');
      if (!popover || popover.hidden) return;
      setHostPopover(false);
      hostButton.focus();
    });

    document.querySelectorAll('dialog').forEach((dialog) => {
      dialog.addEventListener('click', (e) => {
        if (e.target === dialog) {
          dialog.close();
          return;
        }
        const closer = e.target.closest ? e.target.closest('[data-close-dialog]') : null;
        if (closer && dialog.open) dialog.close();
      });
    });

    document.addEventListener('visibilitychange', () => {
      if (document.visibilityState === 'visible') {
        loopKey = '';
        renderAll();
        refreshDevices();
      } else {
        syncScreenshotLoop();
      }
    });
  }

  // -------------------------------------------------------------------------
  // Boot
  // -------------------------------------------------------------------------

  async function init() {
    wireEvents();
    updateApiPill(null);
    populateGpuOptions();
    renderAll();
    await Promise.allSettled([loadConfig(), loadPrereqs()]);
    renderAll();
    await refreshDevices();
    setInterval(() => {
      if (!document.hidden) refreshDevices();
    }, REFRESH_MS);
    setInterval(() => {
      if (!document.hidden) loadPrereqs();
    }, PREREQ_REFRESH_MS);
  }

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', init);
  } else {
    init();
  }
})();
