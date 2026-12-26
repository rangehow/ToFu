// Tofu Browser Bridge — Popup

document.addEventListener('DOMContentLoaded', () => {
  // The badge is DERIVED from the manifest — its hardcoded twin sat at
  // v4.3 through two version bumps and read as "you didn't update".
  const badge = document.getElementById('versionBadge');
  if (badge) badge.textContent = 'v' + chrome.runtime.getManifest().version;
  const statusDot = document.getElementById('statusDot');
  const statusText = document.getElementById('statusText');
  const statusReason = document.getElementById('statusReason');
  const transportBadge = document.getElementById('transportBadge');
  const savedServersRow = document.getElementById('savedServersRow');
  const savedServersSelect = document.getElementById('savedServersSelect');
  const serverInput = document.getElementById('serverUrl');
  const saveBtn = document.getElementById('saveBtn');
  const secretInput = document.getElementById('bridgeSecret');
  const saveSecretBtn = document.getElementById('saveSecretBtn');
  const secretNote = document.getElementById('secretNote');
  const toggleBtn = document.getElementById('toggleBtn');
  const statsDiv = document.getElementById('stats');
  const repairRow = document.getElementById('repairRow');
  const repairBtn = document.getElementById('repairBtn');
  const clientIdChip = document.getElementById('clientIdText');
  const serverNote = document.getElementById('serverNote');

  const SECRET_PLACEHOLDER_DEFAULT = 'paste an agents:bridge key (tofu_live_…)';
  const SECRET_PLACEHOLDER_SET = '••••••••  (configured — save empty to clear)';
  let lastSavedServersKey = '';
  let pollIntervalId = null;

  function updateSecretPlaceholder(hasSecret) {
    if (!secretInput) return;
    secretInput.placeholder = hasSecret ? SECRET_PLACEHOLDER_SET : SECRET_PLACEHOLDER_DEFAULT;
  }

  function renderSavedServers(servers, activeUrl) {
    if (!savedServersRow || !savedServersSelect) return;
    const list = Array.isArray(servers) ? servers.filter(Boolean) : [];
    const current = activeUrl || '';
    const show = list.length > 1 || (list.length === 1 && current && list[0] !== current);
    if (!show) {
      savedServersRow.style.display = 'none';
      lastSavedServersKey = '';
      return;
    }
    savedServersRow.style.display = '';
    const renderKey = JSON.stringify({ list, current });
    if (renderKey === lastSavedServersKey || document.activeElement === savedServersSelect) {
      return;
    }
    lastSavedServersKey = renderKey;
    const options = [];
    if (current && !list.includes(current)) {
      const opt = document.createElement('option');
      opt.value = current;
      opt.textContent = current;
      options.push(opt);
    }
    for (const url of list) {
      const opt = document.createElement('option');
      opt.value = url;
      opt.textContent = url;
      options.push(opt);
    }
    savedServersSelect.replaceChildren(...options);
    if (current) savedServersSelect.value = current;
  }

  // A poll refresh must never fight the user's keyboard: an auto-refreshed
  // field is written ONLY when it is neither focused nor dirty. The dirty
  // latch is set by the user's first keystroke and cleared when the value
  // is committed (save) — the popup always opens clean. EVERY field the
  // 2s poll ever refreshes must go through this gate.
  function guardedField(input) {
    let revision = 0;
    input.addEventListener('input', () => { revision += 1; input.dataset.dirty = '1'; });
    return {
      get revision() { return revision; },
      refresh(value) {
        if (document.activeElement === input || input.dataset.dirty === '1') return;
        input.value = value;
      },
      commit() { delete input.dataset.dirty; },
    };
  }
  const serverField = guardedField(serverInput);

  function setStatus(word, reason, dotState) {
    statusDot.className = 'status-dot ' + dotState;
    statusText.textContent = word;
    statusReason.textContent = reason;
  }

  function statTile(value, label, isBad) {
    const div = document.createElement('div');
    div.className = 'stat' + (isBad ? ' stat-bad' : '');
    const num = document.createElement('span');
    num.className = 'stat-num';
    num.textContent = value;
    const lab = document.createElement('span');
    lab.className = 'stat-label';
    lab.textContent = label;
    div.append(num, lab);
    return div;
  }

  function flashSaved(btn, label = 'Saved') {
    btn.textContent = label;
    setTimeout(() => { btn.textContent = 'Save'; }, 1500);
  }

  function updateStatus() {
    chrome.runtime.sendMessage({ type: 'getStatus' }, (resp) => {
      if (chrome.runtime.lastError || !resp) {
        setStatus('Offline', 'Service worker inactive — reopen the popup or reload the extension.', 'disconnected');
        if (transportBadge) transportBadge.style.display = 'none';
        return;
      }

      if (resp.connected) {
        setStatus('Connected', 'Commands from your Tofu server run in this browser.', 'connected');
      } else if (!resp.pollActive) {
        setStatus('Paused', 'Polling is off — the bridge accepts no commands.', 'paused');
      } else {
        setStatus('Disconnected', resp.lastError || 'Reaching for the server…', 'disconnected');
      }

      if (transportBadge) {
        if (resp.connected) {
          const isWs = resp.transport === 'ws';
          transportBadge.textContent = isWs ? 'WebSocket' : 'HTTP Poll';
          transportBadge.className = 'transport-badge ' + (isWs ? 'transport-ws' : 'transport-poll');
          transportBadge.style.display = '';
        } else {
          transportBadge.style.display = 'none';
        }
      }

      // Derive repair button state solely from background repairBusy/needsRepair
      // state rather than matching display text, so stale labels never stick.
      if (repairRow) {
        repairRow.style.display = (!resp.connected && resp.needsRepair) ? '' : 'none';
        if (repairBtn) {
          if (resp.repairBusy) {
            repairBtn.disabled = true;
            repairBtn.textContent = 'Re-pairing…';
          } else {
            repairBtn.disabled = false;
            repairBtn.textContent = 'Re-pair now';
          }
        }
      }

      if (resp.serverUrl && serverInput) {
        serverField.refresh(resp.serverUrl);
      }
      if (typeof resp.hasBridgeSecret === 'boolean') {
        updateSecretPlaceholder(resp.hasBridgeSecret);
      }
      if (Array.isArray(resp.savedServers)) {
        renderSavedServers(resp.savedServers, resp.serverUrl);
      }

      toggleBtn.textContent = resp.pollActive ? 'Pause' : 'Resume';

      // Client ID chip: truncated for layout, click copies the full ID.
      if (clientIdChip && resp.clientId) {
        clientIdChip.textContent = resp.clientId.substring(0, 12) + '…';
        clientIdChip.dataset.full = resp.clientId;
        clientIdChip.title = resp.clientId + ' — click to copy';
      }

      if (statsDiv) {
        const failed = resp.commandsFailed || 0;
        statsDiv.replaceChildren(
          statTile(resp.commandsExecuted || 0, 'Executed', false),
          statTile(failed, 'Failed', failed > 0),
          statTile(resp.resultQueue || 0, 'Queued', false),
          statTile(resp.inflight || 0, 'In-flight', false),
        );
      }
    });
  }

  function showServerNote(text, isBad) {
    serverNote.textContent = text;
    serverNote.className = 'server-note' + (isBad ? ' server-note-bad' : '');
  }

  function showSecretNote(text, isBad) {
    if (!secretNote) return;
    secretNote.textContent = text;
    secretNote.className = 'server-note' + (isBad ? ' server-note-bad' : '');
  }

  function submitServer(url, submittedRevision) {
    saveBtn.disabled = true;
    if (savedServersSelect) savedServersSelect.disabled = true;
    showServerNote('Checking…', false);
    chrome.runtime.sendMessage({ type: 'setServer', url }, (resp) => {
      saveBtn.disabled = false;
      if (savedServersSelect) savedServersSelect.disabled = false;
      if (chrome.runtime.lastError || !resp) {
        showServerNote('Service worker inactive — reopen the popup and save again.', true);
        return;
      }
      if (!resp.ok) {
        showServerNote(resp.error, true);
        return;
      }
      if (submittedRevision === null || serverField.revision === submittedRevision) {
        serverField.commit();
        serverField.refresh(resp.url);
      }
      if (typeof resp.hasBridgeSecret === 'boolean') {
        updateSecretPlaceholder(resp.hasBridgeSecret);
      }
      if (Array.isArray(resp.savedServers)) {
        lastSavedServersKey = '';
        renderSavedServers(resp.savedServers, resp.url);
      }
      showSecretNote('', false);
      showServerNote(resp.verified
        ? (resp.changed ? 'Using ' + resp.url + ' (Tofu server confirmed).' : 'Tofu server confirmed.')
        : resp.warning, !resp.verified);
      flashSaved(saveBtn);
      setTimeout(updateStatus, 500);
    });
  }

  // The background's resolver is the one authority: the popup only shows
  // its verdict and writes the normalized address back into the field.
  saveBtn.addEventListener('click', () => {
    submitServer(serverInput.value, serverField.revision);
  });

  if (savedServersSelect) {
    savedServersSelect.addEventListener('change', () => {
      const target = savedServersSelect.value;
      if (!target) return;
      submitServer(target, null);
    });
  }

  saveSecretBtn.addEventListener('click', () => {
    const secret = secretInput.value;
    saveSecretBtn.disabled = true;
    chrome.runtime.sendMessage({ type: 'setBridgeSecret', secret }, (resp) => {
      saveSecretBtn.disabled = false;
      if (chrome.runtime.lastError || !resp) {
        showSecretNote('Service worker inactive — reopen the popup and try again.', true);
        return;
      }
      if (!resp.ok) {
        showSecretNote(resp.error || 'Could not update bridge key.', true);
        return;
      }
      secretInput.value = '';
      updateSecretPlaceholder(!!resp.hasBridgeSecret);
      showSecretNote(
        resp.hasBridgeSecret
          ? 'Bridge key saved for this server.'
          : 'Bridge key cleared for this server.',
        false,
      );
      flashSaved(saveSecretBtn, resp.hasBridgeSecret ? 'Saved' : 'Cleared');
      setTimeout(updateStatus, 500);
    });
  });

  if (repairBtn) {
    repairBtn.addEventListener('click', () => {
      repairBtn.disabled = true;
      repairBtn.textContent = 'Re-pairing…';
      chrome.runtime.sendMessage({ type: 'repairNow' }, (resp) => {
        if (chrome.runtime.lastError) {
          repairBtn.disabled = false;
          repairBtn.textContent = 'Re-pair now';
          showServerNote('Service worker inactive — reopen the popup and try again.', true);
          return;
        }
        repairBtn.disabled = false;
        repairBtn.textContent = (resp && resp.ok) ? 'Re-paired' : 'Re-pair now';
        setTimeout(updateStatus, 500);
      });
    });
  }

  toggleBtn.addEventListener('click', () => {
    chrome.runtime.sendMessage({ type: 'toggle' }, (resp) => {
      if (chrome.runtime.lastError || !resp) {
        showServerNote('Service worker inactive — reopen the popup and try again.', true);
        return;
      }
      if (resp.error) {
        showServerNote(resp.error, true);
      } else {
        showServerNote('', false);
      }
      setTimeout(updateStatus, 300);
    });
  });

  if (clientIdChip) {
    clientIdChip.addEventListener('click', () => {
      const full = clientIdChip.dataset.full;
      if (!full || !navigator.clipboard) return;
      navigator.clipboard.writeText(full).then(() => {
        const shown = clientIdChip.textContent;
        clientIdChip.textContent = 'Copied';
        setTimeout(() => { clientIdChip.textContent = shown; }, 900);
      }, () => {});
    });
  }

  const cleanupTimers = () => {
    if (pollIntervalId !== null) {
      clearInterval(pollIntervalId);
      pollIntervalId = null;
    }
  };
  window.addEventListener('pagehide', cleanupTimers);
  window.addEventListener('unload', cleanupTimers);

  updateStatus();
  pollIntervalId = setInterval(updateStatus, 2000);
});
