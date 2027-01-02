/* Optional A/B firmware update panel for the local WebUI. Writes are
 * default-off on the device and require local provisioning of
 * ota_write_enabled. Nothing is read, hashed, uploaded or rebooted until an
 * explicit user action. No dynamic HTML, storage, cookies, logging or
 * automatic reboot. Read-only status polling runs only while an update is
 * active; a missing status route (404/503) on older firmware is ignored. */
(function (root) {
  'use strict';
  const STATUS_URL = '/api/v1/firmware/update/status';
  const UPDATE_URL = '/api/v1/firmware/update';
  const REBOOT_URL = '/api/v1/firmware/reboot';
  const MAX_BYTES = 16 * 1024 * 1024;
  const FIT_HEADER_SIZE = 40;
  const FIT_MAGIC = 0xD00DFEED;
  const SCHEMA_VERSION = 1;
  const BOARD = 'catplay,v851se-yunlian';
  const MAX_STATUS_BYTES = 4096;
  const MAX_ERROR_BYTES = 2048;
  const MAX_MANIFEST_BYTES = 512;
  const MAX_RESPONSE_BYTES = 2048;
  const POLL_MS = 1500;
  const CONFIRM_MS = 10000;
  const REQUEST_TIMEOUT_MS = 4000;
  const UPLOAD_TIMEOUT_MS = 65000;
  const STATES = Object.freeze([
    'idle', 'uploading', 'verifying', 'writing_inactive',
    'pending_reboot', 'confirmed', 'rolled_back', 'failed',
  ]);
  const ACTIVE_STATES = new Set(['uploading', 'verifying', 'writing_inactive']);
  const SLOTS = Object.freeze(['fit_a', 'fit_b']);
  const STATUS_KEYS = Object.freeze([
    'state', 'ota_enabled', 'active_slot', 'target_slot', 'boot_attempts', 'error',
  ]);
  const STATE_LABELS = Object.freeze({
    idle: 'Idle', uploading: 'Uploading', verifying: 'Verifying',
    writing_inactive: 'Writing inactive slot', pending_reboot: 'Pending reboot',
    confirmed: 'Confirmed', rolled_back: 'Rolled back', failed: 'Failed',
  });
  const encoder = new TextEncoder();
  const fail = () => { throw new Error('Invalid firmware update status'); };
  const isSlot = (value) => value === null || SLOTS.includes(value);
  const safeCode = (value) => typeof value === 'string' && /^[a-z][a-z0-9_]{0,63}$/.test(value);
  const ERROR_MESSAGES = Object.freeze({
    ota_disabled: 'OTA writes are disabled on this device (503 ota_disabled). Local provisioning is required.',
    ota_unavailable: 'The OTA update service is unavailable on this device (503 ota_unavailable).',
    downgrade_requires_override: 'This image looks like a downgrade. Confirm Allow downgrade only if intentional, then try again.',
    ota_busy: 'Another firmware update is already active or pending reboot. Refresh status before uploading again.',
    reboot_unavailable: 'Reboot to the new slot is not provisioned on this device (503 reboot_unavailable).',
    not_persisted_in_recovery: 'The device is in recovery mode and refused a persisted write (409 not_persisted_in_recovery).',
    no_pending_update: 'There is no pending firmware update to reboot into.',
    upload_too_large: 'The image exceeds the 16 MiB slot limit (413 upload_too_large).',
    invalid_fit_magic: 'The device rejected the image because the FIT magic was invalid.',
    invalid_fit_header: 'The device rejected the FIT header.',
    hash_mismatch: 'The device rejected the image because its SHA-256 digest did not match.',
    wrong_board: 'The image targets a different board.',
    unsupported_schema: 'The firmware manifest schema was rejected.',
    invalid_manifest: 'The firmware manifest was rejected by the device.',
    truncated_upload: 'The upload was truncated before completion.',
    invalid_state: 'The device is not in a state that allows this firmware update request.',
    active_slot_unknown: 'The device could not determine its active firmware slot.',
    refuse_active_slot: 'The device refused to write over its active firmware slot.',
    flash_write_failed: 'The device could not write the inactive firmware slot.',
    forbidden: 'The device refused this request (403 forbidden).',
    unsupported_media_type: 'The device rejected the upload media type (415).',
  });
  function validateStatus(raw) {
    if (typeof raw !== 'string' || encoder.encode(raw).length > MAX_STATUS_BYTES) fail();
    let data;
    try { data = JSON.parse(raw); } catch { fail(); }
    if (!data || typeof data !== 'object' || Array.isArray(data)) fail();
    const keys = Object.keys(data);
    if (keys.some((key) => key !== 'schema_version' && !STATUS_KEYS.includes(key))) fail();
    for (const key of STATUS_KEYS) if (!Object.hasOwn(data, key)) fail();
    if (Object.hasOwn(data, 'schema_version') && data.schema_version !== SCHEMA_VERSION) fail();
    if (!STATES.includes(data.state) || typeof data.ota_enabled !== 'boolean') fail();
    if (!isSlot(data.active_slot) || !isSlot(data.target_slot)) fail();
    if (!Number.isSafeInteger(data.boot_attempts) || data.boot_attempts < 0 || data.boot_attempts > 255) fail();
    if (data.error !== null && !safeCode(data.error)) fail();
    return data;
  }
  function versionProblem(value) {
    if (typeof value !== 'string') return 'Enter a firmware version label.';
    const text = value.trim();
    if (!text) return 'Enter a firmware version label.';
    const bytes = encoder.encode(text).length;
    if (bytes > 64) return 'Firmware version must be at most 64 bytes.';
    if (!/^[A-Za-z0-9]/.test(text) || !/^[A-Za-z0-9 ._+\-]+$/.test(text) || text.includes('..')) {
      return 'Firmware version must start with a letter or digit and use only letters, digits, spaces or . _ + - without "..".';
    }
    return null;
  }
  function fitProblem(bytes) {
    if (!(bytes instanceof Uint8Array)) return 'The selected file did not provide image bytes.';
    if (bytes.byteLength > MAX_BYTES) {
      return `Image is too large (${bytes.byteLength} bytes). The maximum FIT slot size is 16 MiB (${MAX_BYTES} bytes).`;
    }
    if (bytes.byteLength < FIT_HEADER_SIZE) {
      return `Image is smaller than the ${FIT_HEADER_SIZE}-byte FIT header.`;
    }
    const magic = ((bytes[0] << 24) | (bytes[1] << 16) | (bytes[2] << 8) | bytes[3]) >>> 0;
    if (magic !== FIT_MAGIC) return 'Image does not start with the FIT magic (0xD00DFEED).';
    return null;
  }
  const SHA256_K = new Uint32Array([
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
  ]);
  function sha256Compress(bytes, offset, state, words) {
    for (let i = 0; i < 16; i += 1) {
      const j = offset + i * 4;
      words[i] = ((bytes[j] << 24) | (bytes[j + 1] << 16) | (bytes[j + 2] << 8) | bytes[j + 3]) >>> 0;
    }
    for (let i = 16; i < 64; i += 1) {
      const x = words[i - 15];
      const y = words[i - 2];
      const s0 = ((x >>> 7) | (x << 25)) ^ ((x >>> 18) | (x << 14)) ^ (x >>> 3);
      const s1 = ((y >>> 17) | (y << 15)) ^ ((y >>> 19) | (y << 13)) ^ (y >>> 10);
      words[i] = (words[i - 16] + s0 + words[i - 7] + s1) >>> 0;
    }
    let a = state[0], b = state[1], c = state[2], d = state[3];
    let e = state[4], f = state[5], g = state[6], h = state[7];
    for (let i = 0; i < 64; i += 1) {
      const S1 = ((e >>> 6) | (e << 26)) ^ ((e >>> 11) | (e << 21)) ^ ((e >>> 25) | (e << 7));
      const ch = (e & f) ^ (~e & g);
      const t1 = (h + S1 + ch + SHA256_K[i] + words[i]) >>> 0;
      const S0 = ((a >>> 2) | (a << 30)) ^ ((a >>> 13) | (a << 19)) ^ ((a >>> 22) | (a << 10));
      const maj = (a & b) ^ (a & c) ^ (b & c);
      const t2 = (S0 + maj) >>> 0;
      h = g; g = f; f = e; e = (d + t1) >>> 0;
      d = c; c = b; b = a; a = (t1 + t2) >>> 0;
    }
    state[0] = (state[0] + a) >>> 0;
    state[1] = (state[1] + b) >>> 0;
    state[2] = (state[2] + c) >>> 0;
    state[3] = (state[3] + d) >>> 0;
    state[4] = (state[4] + e) >>> 0;
    state[5] = (state[5] + f) >>> 0;
    state[6] = (state[6] + g) >>> 0;
    state[7] = (state[7] + h) >>> 0;
  }
  function sha256HexPure(input) {
    const bytes = input instanceof Uint8Array ? input : new Uint8Array(input);
    const state = new Uint32Array([
      0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
      0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ]);
    const words = new Uint32Array(64);
    const block = new Uint8Array(64);
    const len = bytes.byteLength;
    const full = len - (len % 64);
    for (let offset = 0; offset < full; offset += 64) sha256Compress(bytes, offset, state, words);
    const rem = len - full;
    block.set(bytes.subarray(full), 0);
    block[rem] = 0x80;
    block.fill(0, rem + 1);
    if (rem >= 56) {
      sha256Compress(block, 0, state, words);
      block.fill(0);
    }
    const hi = Math.floor(len / 0x20000000) >>> 0;
    const lo = (len << 3) >>> 0;
    block[56] = hi >>> 24;
    block[57] = hi >>> 16;
    block[58] = hi >>> 8;
    block[59] = hi & 0xff;
    block[60] = lo >>> 24;
    block[61] = lo >>> 16;
    block[62] = lo >>> 8;
    block[63] = lo & 0xff;
    sha256Compress(block, 0, state, words);
    let out = '';
    for (let i = 0; i < 8; i += 1) out += (state[i] >>> 0).toString(16).padStart(8, '0');
    return out;
  }
  async function sha256Hex(bytes, cryptoApi) {
    const subtle = cryptoApi?.subtle;
    if (subtle && typeof subtle.digest === 'function') {
      try {
        const digest = await subtle.digest('SHA-256', bytes);
        let view;
        if (typeof ArrayBuffer !== 'undefined' && digest instanceof ArrayBuffer) {
          view = new Uint8Array(digest);
        } else if (ArrayBuffer.isView(digest)) {
          view = new Uint8Array(digest.buffer, digest.byteOffset, digest.byteLength);
        } else {
          return sha256HexPure(bytes);
        }
        if (view.byteLength !== 32) return sha256HexPure(bytes);
        let out = '';
        for (const byte of view) out += byte.toString(16).padStart(2, '0');
        return out;
      } catch {
        return sha256HexPure(bytes);
      }
    }
    return sha256HexPure(bytes);
  }
  function buildManifest({ version, sha256, allow_downgrade }) {
    return {
      schema_version: SCHEMA_VERSION,
      board: BOARD,
      version,
      sha256,
      allow_downgrade: allow_downgrade === true,
    };
  }
  async function readBoundedText(response, limit) {
    const size = response?.headers?.get?.('content-length');
    if (size !== null && size !== undefined &&
        (!/^(0|[1-9][0-9]*)$/.test(String(size)) || Number(size) > limit)) return '';
    const reader = response?.body?.getReader?.();
    if (!reader) {
      if (typeof response?.text !== 'function') return '';
      const text = await response.text();
      if (typeof text !== 'string' || encoder.encode(text).length > limit) return '';
      return text;
    }
    const parts = [];
    let total = 0;
    try {
      while (true) {
        const part = await reader.read();
        if (part.done) break;
        if (!(part.value instanceof Uint8Array)) return '';
        total += part.value.byteLength;
        if (total > limit) {
          try { await reader.cancel(); } catch { /* best effort */ }
          return '';
        }
        parts.push(part.value);
      }
    } finally { reader.releaseLock?.(); }
    const all = new Uint8Array(total);
    let offset = 0;
    for (const part of parts) { all.set(part, offset); offset += part.byteLength; }
    try { return new TextDecoder('utf-8', { fatal: true }).decode(all); } catch { return ''; }
  }
  async function readErrorCode(response) {
    try {
      const raw = await readBoundedText(response, MAX_ERROR_BYTES);
      if (!raw) return null;
      const data = JSON.parse(raw);
      if (!data || typeof data !== 'object' || Array.isArray(data)) return null;
      return safeCode(data.error) ? data.error : null;
    } catch { return null; }
  }
  function failureMessage(prefix, status, code) {
    if (code && Object.hasOwn(ERROR_MESSAGES, code)) {
      if (code === 'ota_disabled') return ERROR_MESSAGES[code];
      return `${prefix}: ${ERROR_MESSAGES[code]}`;
    }
    if (status === 403) return `${prefix}: refused (403). The device denied this request.`;
    if (status === 404) return `${prefix}: unavailable (404). This firmware does not expose the route.`;
    if (status === 405) return `${prefix}: unavailable (405). This firmware does not support this request.`;
    if (status === 413) return `${prefix}: image rejected as too large (413).`;
    if (status === 503) return `${prefix}: device service unavailable (503). Try again later.`;
    if (typeof status === 'number') {
      return `${prefix}: not accepted (${status}). Check the image and refresh status before trying again.`;
    }
    return `${prefix}: not confirmed. Check the device and refresh status before trying again.`;
  }
  function statusMessage(status) {
    if (!status) return 'Firmware update status is not reported by this firmware. Refresh to retry.';
    if (status.ota_enabled === false) return ERROR_MESSAGES.ota_disabled;
    if (status.state === 'pending_reboot') {
      return `Firmware update pending reboot (pending_reboot). Target slot ${status.target_slot ?? 'unknown'}. Reboot to the new slot when ready.`;
    }
    if (ACTIVE_STATES.has(status.state)) {
      return `Firmware update in progress (${status.state}). Checking status while active.`;
    }
    if (status.state === 'failed') {
      return `Firmware update failed${status.error ? ` (${status.error})` : ''}. Check the image and refresh status before trying again.`;
    }
    if (status.state === 'confirmed') {
      return `Firmware update confirmed on ${status.active_slot ?? 'the active slot'}.`;
    }
    if (status.state === 'rolled_back') return 'Firmware update rolled back to the previous slot.';
    return 'Firmware update status is current. OTA writes are enabled.';
  }
  function init(doc, transport = root.fetch, options = {}) {
    const timers = options.timers || root;
    const clock = typeof options.clock === 'function' ? options.clock : Date.now;
    const cryptoApi = options.crypto !== undefined ? options.crypto : root.crypto;
    const msg = doc.getElementById('firmwareUpdateMessage');
    const area = doc.getElementById('firmwareUpdateStatus');
    const fileInput = doc.getElementById('firmwareUpdateFile');
    const fileMessage = doc.getElementById('firmwareUpdateFileMessage');
    const versionInput = doc.getElementById('firmwareUpdateVersion');
    const allowInput = doc.getElementById('firmwareUpdateAllowDowngrade');
    const uploadButton = doc.getElementById('firmwareUploadButton');
    const refreshButton = doc.getElementById('firmwareStatusRefresh');
    const rebootButton = doc.getElementById('firmwareRebootButton');
    let current = null;
    let prepared = null;
    let otaDisabled = false;
    let uploading = false;
    let rebooting = false;
    let refreshing = false;
    let running = true;
    let fileToken = 0;
    let pollTimer = null;
    let confirmTimer = null;
    let statusController = null;
    let uploadController = null;
    let rebootController = null;
    let rebootConfirm = false;
    let rebootUntil = 0;
    let rebootAccepted = false;
    allowInput.checked = false;
    function clearFileInput() {
      try { fileInput.value = ''; } catch { /* strict test input */ }
    }
    function addRow(name, value) {
      const row = doc.createElement('div');
      row.className = 'metric';
      const label = doc.createElement('span');
      label.className = 'metric-label';
      label.textContent = name;
      const field = doc.createElement('span');
      field.className = 'value';
      field.textContent = value === null || value === undefined || value === '' ? 'Unknown' : String(value);
      row.append(label, field);
      area.append(row);
    }
    function renderRows() {
      area.replaceChildren();
      const status = current;
      addRow('Active slot', status?.active_slot ?? 'Unknown');
      addRow('Target slot', status ? (status.target_slot ?? 'None') : 'Unknown');
      addRow('Update state', status ? `${STATE_LABELS[status.state]} (${status.state})` : 'Unknown');
      addRow('OTA writes', status ? (status.ota_enabled ? 'Enabled' : 'Disabled (ota_disabled)') :
        (otaDisabled ? 'Disabled (ota_disabled)' : 'Unknown'));
      addRow('Boot attempts', status ? String(status.boot_attempts) : 'Unknown');
      addRow('Last error', status ? (status.error ?? 'None') : 'Unknown');
    }
    function syncControls() {
      const version = versionInput.value.trim();
      const busy = uploading || rebooting;
      const currentActive = !!current &&
        (ACTIVE_STATES.has(current.state) || current.state === 'pending_reboot');
      const disabled = otaDisabled || current?.ota_enabled === false;
      fileInput.disabled = busy;
      versionInput.disabled = busy;
      allowInput.disabled = busy;
      refreshButton.disabled = busy;
      uploadButton.disabled = busy || !prepared || versionProblem(version) !== null ||
        currentActive || disabled;
      const canReboot = !!current && current.state === 'pending_reboot' &&
        current.ota_enabled === true && !otaDisabled && !busy && !rebootAccepted;
      rebootButton.disabled = !canReboot;
      rebootButton.textContent = rebootConfirm ? 'Confirm reboot to new slot' : 'Reboot to New Slot';
    }
    function cancelPoll() {
      if (pollTimer !== null) {
        timers.clearTimeout(pollTimer);
        pollTimer = null;
      }
    }
    function schedulePoll() {
      cancelPoll();
      if (!running || !current || !ACTIVE_STATES.has(current.state) || doc.hidden === true) return;
      pollTimer = timers.setTimeout(() => {
        pollTimer = null;
        if (!running) return;
        void refreshStatus();
      }, POLL_MS);
      pollTimer?.unref?.();
    }
    function clearConfirmTimer() {
      if (confirmTimer !== null) {
        timers.clearTimeout(confirmTimer);
        confirmTimer = null;
      }
    }
    function startConfirmTimer() {
      clearConfirmTimer();
      if (!rebootConfirm) return;
      confirmTimer = timers.setTimeout(() => {
        confirmTimer = null;
        if (!rebootConfirm) return;
        rebootConfirm = false;
        if (!uploading && !rebooting) {
          msg.textContent = 'Reboot confirmation expired. Select Reboot to New Slot to start again.';
        }
        syncControls();
      }, CONFIRM_MS);
      confirmTimer?.unref?.();
    }
    async function onFileChange() {
      if (uploading || rebooting) return;
      const token = ++fileToken;
      prepared = null;
      syncControls();
      const file = fileInput.files?.[0] || null;
      if (!file) {
        fileMessage.textContent = 'No image selected. Nothing is read until you choose a file.';
        return;
      }
      const name = typeof file.name === 'string' ? file.name : '';
      if (!/\.(?:itb|fit|bin)$/i.test(name)) {
        fileMessage.textContent = 'Choose a FIT image with a .itb, .fit or .bin extension. Nothing was read or uploaded.';
        clearFileInput();
        syncControls();
        return;
      }
      const size = file.size;
      if (!Number.isSafeInteger(size) || size < 0) {
        fileMessage.textContent = 'The selected file size is invalid. Nothing was read or uploaded.';
        clearFileInput();
        syncControls();
        return;
      }
      if (size > MAX_BYTES) {
        fileMessage.textContent = `Image is too large (${size} bytes). The maximum FIT slot size is 16 MiB (${MAX_BYTES} bytes). Nothing was read or uploaded.`;
        clearFileInput();
        syncControls();
        return;
      }
      if (size < FIT_HEADER_SIZE) {
        fileMessage.textContent = `Image is smaller than the ${FIT_HEADER_SIZE}-byte FIT header. Nothing was read or uploaded.`;
        clearFileInput();
        syncControls();
        return;
      }
      fileMessage.textContent = `Reading ${name} locally… Nothing has been uploaded.`;
      let bytes;
      try {
        if (typeof file.arrayBuffer !== 'function') throw new Error('No arrayBuffer');
        const buffer = await file.arrayBuffer();
        bytes = buffer instanceof Uint8Array ? buffer : new Uint8Array(buffer);
      } catch {
        if (token !== fileToken) return;
        fileMessage.textContent = 'Could not read the selected file in this browser. Nothing was uploaded.';
        clearFileInput();
        syncControls();
        return;
      }
      if (token !== fileToken) return;
      if (bytes.byteLength > MAX_BYTES) {
        fileMessage.textContent = `Image is too large (${bytes.byteLength} bytes). The maximum FIT slot size is 16 MiB (${MAX_BYTES} bytes). Nothing was uploaded.`;
        clearFileInput();
        syncControls();
        return;
      }
      const problem = fitProblem(bytes);
      if (problem) {
        fileMessage.textContent = `${problem} Nothing was uploaded.`;
        clearFileInput();
        syncControls();
        return;
      }
      let sha256;
      try {
        sha256 = await sha256Hex(bytes, cryptoApi);
      } catch {
        if (token !== fileToken) return;
        fileMessage.textContent = 'Could not compute the firmware SHA-256 digest; nothing was uploaded.';
        clearFileInput();
        syncControls();
        return;
      }
      if (token !== fileToken) return;
      prepared = { bytes, sha256, byte_len: bytes.byteLength, name };
      fileMessage.textContent = `Selected ${name} (${bytes.byteLength} bytes). SHA-256 ${sha256}. Nothing has been uploaded.`;
      syncControls();
    }
    async function refreshStatus() {
      cancelPoll();
      if (!running || refreshing || uploading || rebooting) return null;
      refreshing = true;
      const controller = new AbortController();
      statusController = controller;
      const timeout = timers.setTimeout(() => controller.abort(), REQUEST_TIMEOUT_MS);
      try {
        const response = await transport(STATUS_URL, {
          method: 'GET', mode: 'same-origin', credentials: 'same-origin', cache: 'no-store',
          redirect: 'error', signal: controller.signal,
        });
        if (response.status === 404 || response.status === 503) {
          const code = await readErrorCode(response);
          if (response.status === 503 && code === 'ota_disabled') {
            otaDisabled = true;
            if (current) current = { ...current, ota_enabled: false };
            renderRows();
            msg.textContent = ERROR_MESSAGES.ota_disabled;
            syncControls();
            return null;
          }
          current = null;
          renderRows();
          msg.textContent = response.status === 404
            ? 'Firmware update status is not reported by this firmware. Refresh to retry.'
            : 'Firmware update status is unavailable on this firmware (503). Refresh to retry.';
          syncControls();
          return null;
        }
        if (!response.ok) {
          const status = response.status;
          const code = await readErrorCode(response);
          current = null;
          renderRows();
          msg.textContent = failureMessage('Firmware update status', status, code);
          syncControls();
          return null;
        }
        const raw = await readBoundedText(response, MAX_STATUS_BYTES);
        let status;
        try { status = validateStatus(raw); } catch {
          current = null;
          renderRows();
          msg.textContent = 'Firmware update status was invalid and was ignored. Refresh to retry.';
          syncControls();
          return null;
        }
        current = status;
        otaDisabled = status.ota_enabled === false;
        if (status.state !== 'pending_reboot') {
          rebootConfirm = false;
          rebootAccepted = false;
          clearConfirmTimer();
        }
        renderRows();
        if (status.state === 'pending_reboot' && rebootAccepted) {
          msg.textContent = 'Reboot request accepted. Waiting for the device to restart; this page may disconnect.';
        } else {
          msg.textContent = statusMessage(status);
        }
        syncControls();
        return status;
      } catch (error) {
        if (!running) return null;
        current = null;
        renderRows();
        msg.textContent = controller.signal.aborted
          ? 'Firmware update status unavailable. Request timed out. Refresh to retry.'
          : 'Firmware update status unavailable. Refresh to retry.';
        syncControls();
        return null;
      } finally {
        timers.clearTimeout(timeout);
        if (statusController === controller) statusController = null;
        refreshing = false;
        schedulePoll();
      }
    }
    async function upload() {
      if (!running || uploading || rebooting) return false;
      if (otaDisabled || current?.ota_enabled === false) {
        msg.textContent = ERROR_MESSAGES.ota_disabled;
        syncControls();
        return false;
      }
      if (current && (ACTIVE_STATES.has(current.state) || current.state === 'pending_reboot')) {
        msg.textContent = 'Firmware update is already active or pending reboot. Refresh status before uploading again.';
        syncControls();
        return false;
      }
      if (!prepared) {
        msg.textContent = 'Choose a valid FIT image first. Nothing was uploaded.';
        syncControls();
        return false;
      }
      const version = versionInput.value.trim();
      const problem = versionProblem(version);
      if (problem) {
        msg.textContent = `${problem} Nothing was uploaded.`;
        syncControls();
        return false;
      }
      const manifest = buildManifest({
        version,
        sha256: prepared.sha256,
        allow_downgrade: allowInput.checked === true,
      });
      const manifestHeader = JSON.stringify(manifest);
      if (encoder.encode(manifestHeader).length > MAX_MANIFEST_BYTES) {
        msg.textContent = 'The firmware manifest is too large. Nothing was uploaded.';
        syncControls();
        return false;
      }
      uploading = true;
      const controller = new AbortController();
      uploadController = controller;
      const timeout = timers.setTimeout(() => controller.abort(), UPLOAD_TIMEOUT_MS);
      syncControls();
      msg.textContent = 'Uploading firmware to the inactive slot… Do not close this page.';
      try {
        const response = await transport(UPDATE_URL, {
          method: 'POST', mode: 'same-origin', credentials: 'same-origin', cache: 'no-store',
          redirect: 'error',
          headers: {
            'Content-Type': 'application/octet-stream',
            'X-CatPlay-Action': '1',
            'X-CatPlay-Firmware-Manifest': manifestHeader,
          },
          body: prepared.bytes,
          signal: controller.signal,
        });
        if (!response.ok) {
          const status = response.status;
          const code = await readErrorCode(response);
          if (status === 503 && code === 'ota_disabled') {
            otaDisabled = true;
            if (current) current = { ...current, ota_enabled: false };
            renderRows();
            msg.textContent = ERROR_MESSAGES.ota_disabled;
            return false;
          }
          msg.textContent = failureMessage('Firmware upload', status, code);
          return false;
        }
        const raw = await readBoundedText(response, MAX_RESPONSE_BYTES);
        let accepted = null;
        try {
          const data = raw ? JSON.parse(raw) : null;
          if (data && data.status === 'pending_reboot' && SLOTS.includes(data.slot) &&
              Number.isSafeInteger(data.boot_attempts) && data.boot_attempts >= 0 &&
              data.boot_attempts <= 255) accepted = data;
        } catch { /* accepted response body is optional */ }
        prepared = null;
        clearFileInput();
        rebootConfirm = false;
        clearConfirmTimer();
        if (accepted) {
          const base = current || {
            state: 'idle', ota_enabled: true, active_slot: null,
            target_slot: null, boot_attempts: 0, error: null,
          };
          current = {
            ...base, state: 'pending_reboot', ota_enabled: true,
            target_slot: accepted.slot, boot_attempts: accepted.boot_attempts, error: null,
          };
          otaDisabled = false;
          renderRows();
          msg.textContent = `Upload accepted (pending_reboot). Firmware written to ${accepted.slot}. Reboot to the new slot when ready.`;
        } else {
          msg.textContent = 'Firmware upload accepted. Refresh update status before rebooting.';
        }
        rebootAccepted = false;
        return true;
      } catch (error) {
        msg.textContent = controller.signal.aborted
          ? 'Firmware upload was not confirmed before timeout. Refresh update status before trying again.'
          : 'Firmware upload not confirmed. Check the connection and refresh update status before trying again.';
        return false;
      } finally {
        timers.clearTimeout(timeout);
        if (uploadController === controller) uploadController = null;
        uploading = false;
        syncControls();
        schedulePoll();
      }
    }
    async function reboot() {
      if (!running || uploading || rebooting) return false;
      if (!current || current.state !== 'pending_reboot') {
        rebootConfirm = false;
        clearConfirmTimer();
        msg.textContent = 'No pending firmware update to reboot into. Refresh update status.';
        syncControls();
        return false;
      }
      if (otaDisabled || current.ota_enabled === false) {
        rebootConfirm = false;
        clearConfirmTimer();
        msg.textContent = ERROR_MESSAGES.ota_disabled;
        syncControls();
        return false;
      }
      if (!rebootConfirm || clock() > rebootUntil) {
        rebootConfirm = true;
        rebootUntil = clock() + CONFIRM_MS;
        msg.textContent = 'Reboot to new slot: select Confirm reboot within 10 seconds. The device will reboot and this page may disconnect.';
        startConfirmTimer();
        syncControls();
        return false;
      }
      rebootConfirm = false;
      clearConfirmTimer();
      rebooting = true;
      const controller = new AbortController();
      rebootController = controller;
      const timeout = timers.setTimeout(() => controller.abort(), REQUEST_TIMEOUT_MS);
      syncControls();
      msg.textContent = 'Requesting reboot to the new slot…';
      try {
        const response = await transport(REBOOT_URL, {
          method: 'POST', mode: 'same-origin', credentials: 'same-origin', cache: 'no-store',
          redirect: 'error',
          headers: { 'Content-Type': 'application/json', 'X-CatPlay-Action': '1' },
          body: JSON.stringify({ confirm: true }),
          signal: controller.signal,
        });
        if (!response.ok) {
          const status = response.status;
          const code = await readErrorCode(response);
          if (status === 503 && code === 'ota_disabled') {
            otaDisabled = true;
            if (current) current = { ...current, ota_enabled: false };
            renderRows();
            msg.textContent = ERROR_MESSAGES.ota_disabled;
            return false;
          }
          msg.textContent = failureMessage('Reboot to new slot', status, code);
          return false;
        }
        rebootAccepted = true;
        msg.textContent = 'Reboot request accepted. The device is restarting; this page may disconnect.';
        return true;
      } catch (error) {
        msg.textContent = controller.signal.aborted
          ? 'Reboot request was not confirmed before timeout. Check the device before trying again.'
          : 'Reboot request not confirmed. Check the device before trying again.';
        return false;
      } finally {
        timers.clearTimeout(timeout);
        if (rebootController === controller) rebootController = null;
        rebooting = false;
        syncControls();
      }
    }
    fileInput.addEventListener('change', () => { void onFileChange(); });
    versionInput.addEventListener('input', syncControls);
    versionInput.addEventListener('change', syncControls);
    uploadButton.addEventListener('click', () => { void upload(); });
    refreshButton.addEventListener('click', () => {
      rebootConfirm = false;
      clearConfirmTimer();
      syncControls();
      void refreshStatus();
    });
    rebootButton.addEventListener('click', () => { void reboot(); });
    doc.addEventListener?.('visibilitychange', () => {
      if (doc.hidden === true) {
        rebootConfirm = false;
        clearConfirmTimer();
        cancelPoll();
        syncControls();
      } else if (current && ACTIVE_STATES.has(current.state)) {
        void refreshStatus();
      }
    });
    renderRows();
    syncControls();
    msg.textContent = 'Checking firmware update status…';
    void refreshStatus();
    return {
      refreshStatus,
      upload,
      reboot,
      stop() {
        running = false;
        cancelPoll();
        clearConfirmTimer();
        statusController?.abort();
        uploadController?.abort();
        rebootController?.abort();
        statusController = null;
        uploadController = null;
        rebootController = null;
      },
      state: () => current,
      prepared: () => prepared,
    };
  }
  const api = {
    STATUS_URL, UPDATE_URL, REBOOT_URL, MAX_BYTES, FIT_MAGIC, FIT_HEADER_SIZE,
    BOARD, SCHEMA_VERSION, validateStatus, versionProblem, fitProblem,
    sha256Hex, sha256HexPure, buildManifest, init,
  };
  if (typeof module !== 'undefined' && module.exports) module.exports = api;
  root.CatPlayFirmwareUpdate = api;
  if (typeof document !== 'undefined' && document.getElementById('firmwareUpdateDetails')) {
    root.CatPlayFirmwareUpdateSession = init(document);
  }
})(typeof window === 'undefined' ? globalThis : window);
