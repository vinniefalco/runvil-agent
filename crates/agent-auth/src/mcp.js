/**
 * Outbound MCP Servers tab and shared editor dialog/drawer fields.
 * Uses strict DOM construction (`textContent`) and never embeds secrets in markup.
 */

const RESERVED_HEADERS = new Set([
  'accept',
  'mcp-session-id',
  'last-event-id',
  'mcp-protocol-version',
  'mcp-method',
  'mcp-name',
  'host',
  'content-type',
  'content-length',
  'transfer-encoding',
]);

let nextId = 1;
function uid(prefix) {
  nextId += 1;
  return `${prefix}-${nextId}`;
}

function el(tag, className, text) {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text != null) node.textContent = text;
  return node;
}

function cloneServerDraft(server) {
  const spec = server.spec;
  if (spec.transport === 'remote') {
    const hints = server.secret_hints ?? Object.create(null);
    return {
      originalName: server.name,
      originalUrl: spec.url,
      name: server.name,
      enabled: Boolean(spec.enabled),
      transport: 'remote',
      url: spec.url,
      command: '',
      argsText: '',
      cwd: '',
      rows: (spec.header_keys ?? []).map((key) => ({
        key,
        value: '',
        hint: Object.hasOwn(hints, key) ? hints[key] : '',
        revealed: false,
        existing: !server.saved_for_other_target && Object.hasOwn(hints, key),
        description: '',
        isRequired: false,
      })),
    };
  }
  const hints = server.secret_hints ?? Object.create(null);
  return {
    originalName: server.name,
    originalUrl: '',
    name: server.name,
    enabled: Boolean(spec.enabled),
    transport: 'local',
    url: '',
    command: spec.command ?? '',
    argsText: (spec.args ?? []).join('\n'),
    cwd: spec.cwd ?? '',
    rows: (spec.env_keys ?? []).map((key) => ({
      key,
      value: '',
      hint: Object.hasOwn(hints, key) ? hints[key] : '',
      revealed: false,
      existing: !server.saved_for_other_target && Object.hasOwn(hints, key),
      description: '',
      isRequired: false,
    })),
  };
}

function blankDraft(prefill = null) {
  if (!prefill) {
    return {
      originalName: null,
      originalUrl: '',
      name: '',
      enabled: true,
      transport: 'remote',
      url: '',
      command: '',
      argsText: '',
      cwd: '',
      requiresManualReview: false,
      rows: [],
    };
  }
  return {
    originalName: null,
    originalUrl: '',
    name: prefill.suggested_name ?? '',
    enabled: !prefill.requires_manual_review,
    transport: prefill.transport === 'local' ? 'local' : 'remote',
    url: prefill.url ?? '',
    command: prefill.command ?? '',
    argsText: (prefill.args ?? []).join('\n'),
    cwd: '',
    requiresManualReview: Boolean(prefill.requires_manual_review),
    rows: (prefill.inputs ?? []).map((input) => ({
      key: input.key ?? '',
      value: input.is_secret ? '' : (input.default_value ?? ''),
      hint: '',
      revealed: false,
      existing: false,
      description: input.description ?? '',
      isRequired: Boolean(input.is_required),
    })),
  };
}

function splitArgsLines(text) {
  if (!text) return [];
  return text.split('\n').filter((line) => line.length > 0);
}

function toPayload(draft, isCreate) {
  const rows = draft.rows
    .map((r) => ({ key: r.key.trim(), value: r.value, existing: r.existing }))
    .filter((r) => r.key.length > 0);
  const kvList = rows.map((r) => {
    const trimmed = r.value.replace(/^\r+|\r+$/g, '').trim();
    if (trimmed.length > 0) return { key: r.key, value: trimmed };
    if (!isCreate && r.existing) return { key: r.key, value: null };
    return { key: r.key, value: '' };
  });
  const base = { enabled: Boolean(draft.enabled) };
  if (isCreate) base.name = draft.name.trim();
  if (draft.transport === 'remote') {
    return Object.assign(base, {
      transport: 'remote',
      url: draft.url.trim(),
      headers: kvList,
    });
  }
  return Object.assign(base, {
    transport: 'local',
    command: draft.command.trim(),
    args: splitArgsLines(draft.argsText),
    cwd: draft.cwd.trim() || null,
    env: kvList,
  });
}

function localDraftIssues(draft, existingNames, isCreate) {
  const errors = [];
  const warnings = [];
  const name = draft.name.trim();
  if (isCreate) {
    if (!name) errors.push('Enter a short local name for this server.');
    else if (existingNames.has(name)) {
      errors.push(`A server named "${name}" already exists. Choose a different name.`);
    }
  }
  const seenKeys = new Set();
  for (const row of draft.rows) {
    const key = row.key.trim();
    if (!key) continue;
    const dedup = draft.transport === 'remote' ? key.toLowerCase() : key;
    if (seenKeys.has(dedup)) {
      errors.push(`Duplicate ${draft.transport === 'remote' ? 'header' : 'environment variable'} "${key}".`);
    }
    seenKeys.add(dedup);
    if (draft.transport === 'remote' && RESERVED_HEADERS.has(dedup)) {
      errors.push(`Header "${key}" is reserved by the MCP client.`);
    }
    if (draft.transport === 'local' && key.includes('=')) {
      errors.push(`Environment variable "${key}" must not contain "=".`);
    }
  }
  if (draft.transport === 'remote') {
    const url = draft.url.trim();
    if (!url) errors.push('Enter a Streamable HTTP URL.');
    else if (!/^https?:\/\//i.test(url)) {
      errors.push('URL must start with http:// or https://.');
    } else if (!url.includes('${')) {
      try {
        const parsed = new URL(url);
        const isLoopback =
          parsed.hostname === 'localhost' ||
          parsed.hostname === '127.0.0.1' ||
          parsed.hostname === '[::1]' ||
          parsed.hostname.startsWith('127.');
        if (parsed.protocol === 'http:' && !isLoopback) {
          warnings.push('Remote URL uses http:// instead of https:// on a non-loopback host.');
        }
      } catch {
        errors.push('Enter a valid HTTP or HTTPS URL.');
      }
    }
  } else {
    if (!draft.command.trim()) errors.push('Enter an executable name or path.');
    if (draft.requiresManualReview) {
      warnings.push('Imported local server: review the executable and arguments before enabling.');
    }
  }
  return { errors, warnings };
}

function canTestDraft(draft, isCreate) {
  if (draft.transport !== 'remote') return false;
  if (!draft.url.trim()) return false;
  const usesSaved = draft.rows.some(
    (r) => r.key.trim().length > 0 && r.value.trim().length === 0 && r.existing,
  );
  if (usesSaved && (isCreate || draft.url.trim() !== draft.originalUrl)) {
    return false;
  }
  return true;
}

function statusDescriptor(server, probe) {
  if (!server.spec.enabled) {
    return { led: 'led', chip: 'chip', label: 'Disabled', text: 'Disabled (credentials preserved).' };
  }
  if (probe) {
    if (probe.status === 'valid' || probe.status === 'valid_rate_limited') {
      return { led: 'led led--amber', chip: 'chip chip--warn', label: 'Reachable', text: probe.message };
    }
    return { led: 'led led--red', chip: 'chip chip--bad', label: 'Ping failed', text: probe.message };
  }
  if (server.saved_for_other_target) {
    return {
      led: 'led led--amber',
      chip: 'chip chip--warn',
      label: 'Re-enter secrets',
      text: 'Stored credentials are bound to a different target and are withheld.',
    };
  }
  if (server.target_error) {
    return { led: 'led led--amber', chip: 'chip chip--warn', label: 'Warning', text: server.target_error };
  }
  if ((server.warnings ?? []).length > 0) {
    return { led: 'led led--amber', chip: 'chip chip--warn', label: 'Warning', text: server.warnings.join(' ') };
  }
  return { led: 'led', chip: 'chip', label: 'Untested', text: 'Not probed yet.' };
}

function buildEditorFields({ draft, isCreate, existingNames, onMutate, onClearProbe }) {
  const wrap = el('div', 'mcp-editor-fields');
  const errorBox = el('div', 'mcp-feedback mcp-feedback--err');
  errorBox.hidden = true;
  const warnBox = el('div', 'mcp-feedback mcp-feedback--warn');
  warnBox.hidden = true;
  const feedbackId = uid('mcp-fb');
  errorBox.id = feedbackId;

  const updateInlineFeedback = () => {
    const { errors, warnings } = localDraftIssues(draft, existingNames, isCreate);
    errorBox.textContent = errors.join(' ');
    errorBox.hidden = errors.length === 0;
    warnBox.textContent = warnings.join(' ');
    warnBox.hidden = warnings.length === 0;
    return { errors, warnings };
  };

  let firstAttention = null;

  if (isCreate) {
    const grp = el('div', 'field-group');
    const nameId = uid('mcp-name');
    const lbl = el('label', '', 'Server name (namespace)');
    lbl.htmlFor = nameId;
    const inp = el('input', 'plain-input');
    inp.id = nameId;
    inp.type = 'text';
    inp.autocomplete = 'off';
    inp.spellcheck = false;
    inp.placeholder = 'e.g. github or notes';
    inp.value = draft.name;
    inp.setAttribute('aria-describedby', feedbackId);
    inp.addEventListener('input', () => {
      draft.name = inp.value;
      updateInlineFeedback();
      onMutate();
    });
    grp.append(lbl, inp);
    wrap.append(grp);
    if (!draft.name.trim() || existingNames.has(draft.name.trim())) {
      firstAttention = inp;
    }
  }

  const topRow = el('div', 'mcp-top-row');
  const enabledWrap = el('label', 'mcp-check');
  const enabledId = uid('mcp-enabled');
  enabledWrap.htmlFor = enabledId;
  const enabledChk = el('input');
  enabledChk.id = enabledId;
  enabledChk.type = 'checkbox';
  enabledChk.checked = Boolean(draft.enabled);
  enabledChk.addEventListener('change', () => {
    draft.enabled = enabledChk.checked;
    onMutate();
  });
  enabledWrap.append(enabledChk, el('span', '', 'Enabled on next launch'));

  const transportGrp = el('div', 'mcp-transport-field');
  const transId = uid('mcp-trans');
  const transLbl = el('label', '', 'Transport');
  transLbl.htmlFor = transId;
  const transSel = el('select', 'select-input');
  transSel.id = transId;
  const optRemote = el('option', '', 'Remote HTTP (Streamable HTTP)');
  optRemote.value = 'remote';
  const optLocal = el('option', '', 'Local command (stdio)');
  optLocal.value = 'local';
  transSel.append(optRemote, optLocal);
  transSel.value = draft.transport;
  transportGrp.append(transLbl, transSel);
  topRow.append(enabledWrap, transportGrp);
  wrap.append(topRow);

  const bodyHost = el('div', 'mcp-transport-body');
  wrap.append(bodyHost);

  const renderTransportBody = () => {
    bodyHost.textContent = '';
    if (draft.transport === 'remote') {
      const urlGrp = el('div', 'field-group');
      const urlId = uid('mcp-url');
      const urlLbl = el('label', '', 'Endpoint URL');
      urlLbl.htmlFor = urlId;
      const urlInp = el('input', 'url-input');
      urlInp.id = urlId;
      urlInp.type = 'url';
      urlInp.style.width = '100%';
      urlInp.style.minWidth = '0';
      urlInp.autocomplete = 'off';
      urlInp.spellcheck = false;
      urlInp.placeholder = 'https://example.test/mcp';
      urlInp.value = draft.url;
      urlInp.setAttribute('aria-describedby', feedbackId);
      urlInp.addEventListener('input', () => {
        draft.url = urlInp.value;
        onClearProbe();
        updateInlineFeedback();
        onMutate();
      });
      urlGrp.append(urlLbl, urlInp);
      bodyHost.append(urlGrp);
      if (!firstAttention && !draft.url.trim()) firstAttention = urlInp;
    } else {
      const cmdGrp = el('div', 'field-group');
      const cmdId = uid('mcp-cmd');
      const cmdLbl = el('label', '', 'Executable (direct binary; .exe required on Windows)');
      cmdLbl.htmlFor = cmdId;
      const cmdInp = el('input', 'url-input');
      cmdInp.id = cmdId;
      cmdInp.type = 'text';
      cmdInp.style.width = '100%';
      cmdInp.style.minWidth = '0';
      cmdInp.autocomplete = 'off';
      cmdInp.spellcheck = false;
      cmdInp.placeholder = 'e.g. C:\\tools\\notes-server.exe or notes-server';
      cmdInp.value = draft.command;
      cmdInp.setAttribute('aria-describedby', feedbackId);
      cmdInp.addEventListener('input', () => {
        draft.command = cmdInp.value;
        updateInlineFeedback();
        onMutate();
      });
      cmdGrp.append(cmdLbl, cmdInp);

      const argsGrp = el('div', 'field-group');
      const argsId = uid('mcp-args');
      const argsLbl = el('label', '', 'Arguments (one literal argument per line)');
      argsLbl.htmlFor = argsId;
      const argsArea = el('textarea', 'mcp-textarea');
      argsArea.id = argsId;
      argsArea.rows = 3;
      argsArea.spellcheck = false;
      argsArea.placeholder = '--stdio';
      argsArea.value = draft.argsText;
      argsArea.addEventListener('input', () => {
        draft.argsText = argsArea.value;
        onMutate();
      });
      argsGrp.append(argsLbl, argsArea);

      const cwdGrp = el('div', 'field-group');
      const cwdId = uid('mcp-cwd');
      const cwdLbl = el('label', '', 'Working directory (optional)');
      cwdLbl.htmlFor = cwdId;
      const cwdInp = el('input', 'url-input');
      cwdInp.id = cwdId;
      cwdInp.type = 'text';
      cwdInp.style.width = '100%';
      cwdInp.style.minWidth = '0';
      cwdInp.autocomplete = 'off';
      cwdInp.spellcheck = false;
      cwdInp.placeholder = 'Absolute directory path';
      cwdInp.value = draft.cwd;
      cwdInp.addEventListener('input', () => {
        draft.cwd = cwdInp.value;
        onMutate();
      });
      cwdGrp.append(cwdLbl, cwdInp);

      bodyHost.append(cmdGrp, argsGrp, cwdGrp);
      if (!firstAttention && !draft.command.trim()) firstAttention = cmdInp;
    }

    const kvSection = el('fieldset', 'mcp-kv-fieldset');
    const legend = el(
      'legend',
      'mcp-kv-legend',
      draft.transport === 'remote' ? 'HTTP headers (encrypted)' : 'Environment variables (encrypted)',
    );
    kvSection.append(legend);
    const kvList = el('div', 'mcp-kv-list');
    kvSection.append(kvList);

    const renderRows = () => {
      kvList.textContent = '';
      for (let i = 0; i < draft.rows.length; i += 1) {
        const row = draft.rows[i];
        const rowEl = el('div', 'mcp-kv-row');
        const kInp = el('input', 'url-input mcp-kv-key');
        kInp.type = 'text';
        kInp.autocomplete = 'off';
        kInp.spellcheck = false;
        kInp.placeholder = draft.transport === 'remote' ? 'Header name' : 'ENV_NAME';
        kInp.setAttribute('aria-label', draft.transport === 'remote' ? 'Header name' : 'Environment variable name');
        kInp.value = row.key;
        kInp.addEventListener('input', () => {
          row.key = kInp.value;
          onClearProbe();
          updateInlineFeedback();
          onMutate();
        });

        const valWrap = el('div', 'key-input-wrap mcp-kv-val');
        const vInp = el('input', `key-input${row.revealed ? ' revealed' : ''}`);
        vInp.type = 'text';
        vInp.autocomplete = 'off';
        vInp.spellcheck = false;
        vInp.setAttribute('aria-label', `${row.key || 'Entry'} value`);
        vInp.placeholder = row.existing
          ? `Keep stored value (${row.hint || 'saved'})`
          : row.description || (draft.transport === 'remote' ? 'Bearer ...' : 'Value');
        vInp.value = row.value;
        vInp.addEventListener('input', () => {
          row.value = vInp.value;
          onClearProbe();
          onMutate();
        });
        if (!firstAttention && row.isRequired && !row.existing && !row.value.trim()) {
          firstAttention = vInp;
        }

        const eye = el('button', 'key-eye', row.revealed ? 'Hide' : 'Show');
        eye.type = 'button';
        eye.addEventListener('click', () => {
          row.revealed = !row.revealed;
          vInp.classList.toggle('revealed', row.revealed);
          eye.textContent = row.revealed ? 'Hide' : 'Show';
        });
        valWrap.append(vInp, eye);

        const rm = el('button', 'button button-ghost mcp-kv-rm', 'Remove');
        rm.type = 'button';
        rm.addEventListener('click', () => {
          draft.rows.splice(i, 1);
          onClearProbe();
          renderRows();
          updateInlineFeedback();
          onMutate();
        });
        rowEl.append(kInp, valWrap, rm);
        kvList.append(rowEl);
      }
    };
    renderRows();

    const addBtn = el(
      'button',
      'button button-outline',
      draft.transport === 'remote' ? '+ Add header' : '+ Add variable',
    );
    addBtn.type = 'button';
    addBtn.addEventListener('click', () => {
      draft.rows.push({
        key: '',
        value: '',
        hint: '',
        revealed: false,
        existing: false,
        description: '',
        isRequired: false,
      });
      renderRows();
      const inputs = kvList.querySelectorAll('.mcp-kv-key');
      inputs.item(inputs.length - 1)?.focus();
      onMutate();
    });
    kvSection.append(addBtn);
    bodyHost.append(kvSection);
  };

  transSel.addEventListener('change', () => {
    draft.transport = transSel.value;
    onClearProbe();
    renderTransportBody();
    updateInlineFeedback();
    onMutate();
  });

  renderTransportBody();
  updateInlineFeedback();
  wrap.append(errorBox, warnBox);

  return {
    element: wrap,
    firstAttention,
    getValidation: updateInlineFeedback,
  };
}

export function createMcpController(ctx) {
  const drafts = new Map();
  const probes = new Map();
  const probeSeq = new Map();
  const busy = new Set();
  let expandedName = null;
  let modalDraft = null;
  let modalProbe = null;
  let modalProbeSeq = 0;
  let modalBusy = false;
  let modalReturnFocus = null;
  let modalReturnScroll = 0;

  const modal = document.getElementById('mcpModal');
  const modalBody = document.getElementById('mcpModalBody');
  const modalTitle = document.getElementById('mcpModalTitle');
  const modalProbeMsg = document.getElementById('mcpModalProbe');
  const modalSaveBtn = document.getElementById('saveMcpBtn');
  const modalTestBtn = document.getElementById('testMcpBtn');
  const modalCancelBtn = document.getElementById('cancelMcpBtn');
  const mainEl = document.querySelector('.main');

  function existingNames() {
    return new Set(ctx.getState().mcpServers.map((s) => s.name));
  }

  function closeModal({ restoreFocus = true } = {}) {
    modal.hidden = true;
    modalDraft = null;
    modalProbe = null;
    modalProbeSeq += 1;
    modalBusy = false;
    modalTestBtn.textContent = 'Test';
    modalSaveBtn.textContent = 'Save Server';
    modalProbeMsg.hidden = true;
    if (restoreFocus) {
      if (mainEl) mainEl.scrollTop = modalReturnScroll;
      if (modalReturnFocus && typeof modalReturnFocus.focus === 'function') {
        modalReturnFocus.focus();
      }
    }
    modalReturnFocus = null;
  }

  function openMcpEditor(prefill = null, returnFocusEl = null) {
    modalReturnFocus = returnFocusEl ?? document.activeElement;
    modalReturnScroll = mainEl ? mainEl.scrollTop : 0;
    modalDraft = blankDraft(prefill);
    modalProbe = null;
    modalProbeSeq += 1;
    modalTitle.textContent = prefill ? 'Review & Add MCP Server' : 'Add MCP Server';
    modalProbeMsg.hidden = true;
    modalBody.textContent = '';

    const syncModalButtons = (validation) => {
      const hasErrors = validation.errors.length > 0;
      modalSaveBtn.disabled = modalBusy || hasErrors;
      modalTestBtn.hidden = modalDraft.transport !== 'remote';
      modalTestBtn.disabled = modalBusy || hasErrors || !canTestDraft(modalDraft, true);
    };

    const editor = buildEditorFields({
      draft: modalDraft,
      isCreate: true,
      existingNames: existingNames(),
      onMutate: () => syncModalButtons(editor.getValidation()),
      onClearProbe: () => {
        modalProbe = null;
        modalProbeSeq += 1;
        modalProbeMsg.hidden = true;
        if (modalBusy && modalTestBtn.textContent === 'Testing...') {
          modalBusy = false;
          modalTestBtn.textContent = 'Test';
        }
      },
    });
    modalBody.append(editor.element);
    syncModalButtons(editor.getValidation());
    modal.hidden = false;
    (editor.firstAttention ?? modalSaveBtn)?.focus();
  }

  async function runVerify(draft, isCreate, seqBump, onDone) {
    const seq = seqBump();
    const payload = {
      name: isCreate ? null : draft.originalName,
      url: draft.url.trim(),
      headers: draft.rows
        .filter((r) => r.key.trim().length > 0)
        .map((r) => ({
          key: r.key.trim(),
          value: r.value.trim().length > 0 ? r.value.trim() : null,
        })),
    };
    try {
      const res = await ctx.api('/api/mcp-servers/verify', {
        method: 'POST',
        body: JSON.stringify(payload),
      });
      onDone(seq, res.outcome, null);
    } catch (err) {
      const message = err instanceof Error ? err.message : String(err);
      onDone(seq, null, message);
    }
  }

  modalTestBtn.addEventListener('click', () => {
    if (!modalDraft || modalBusy) return;
    modalBusy = true;
    modalTestBtn.disabled = true;
    modalTestBtn.textContent = 'Testing...';
    void runVerify(
      modalDraft,
      true,
      () => {
        modalProbeSeq += 1;
        return modalProbeSeq;
      },
      (seq, outcome, error) => {
        if (!modalDraft || seq !== modalProbeSeq) return;
        modalBusy = false;
        modalTestBtn.textContent = 'Test';
        modalProbe = outcome ?? { status: 'unreachable', message: error };
        const ok = modalProbe.status === 'valid' || modalProbe.status === 'valid_rate_limited';
        modalProbeMsg.className = `probe-msg ${ok ? 'probe-msg--warn' : 'probe-msg--err'}`;
        modalProbeMsg.style.marginLeft = '0';
        modalProbeMsg.textContent = modalProbe.message;
        modalProbeMsg.hidden = false;
        modalTestBtn.disabled = !canTestDraft(modalDraft, true);
      },
    );
  });

  modalSaveBtn.addEventListener('click', () => {
    if (!modalDraft || modalBusy) return;
    const savedName = modalDraft.name.trim();
    const payload = toPayload(modalDraft, true);
    ctx.trackSave(`mcp:create:${savedName}`, async () => {
      modalBusy = true;
      modalSaveBtn.disabled = true;
      modalSaveBtn.textContent = 'Saving...';
      try {
        await ctx.api('/api/mcp-servers', {
          method: 'POST',
          body: JSON.stringify(payload),
        });
        closeModal({ restoreFocus: false });
        expandedName = savedName;
        ctx.switchView('mcp');
        await ctx.refreshStatus();
        ctx.showToast(`Saved MCP server "${savedName}".`, 'success');
      } finally {
        modalBusy = false;
        modalSaveBtn.textContent = 'Save Server';
        modalSaveBtn.disabled = false;
      }
    });
  });

  modalCancelBtn.addEventListener('click', () => closeModal({ restoreFocus: true }));
  modal.addEventListener('click', (e) => {
    if (e.target === modal) closeModal({ restoreFocus: true });
  });
  window.addEventListener('keydown', (e) => {
    if (e.key === 'Escape' && !modal.hidden) {
      closeModal({ restoreFocus: true });
    }
  });

  function renderMcpView(root) {
    const state = ctx.getState();
    if (state.mcpOverrideActive) {
      const banner = el(
        'div',
        'glass-card mcp-banner',
        'RUNVIL_MCP_CONFIG is set. Startup uses that JSON file alone instead of the servers saved below.',
      );
      root.append(banner);
    }

    const note = el(
      'p',
      'mcp-note',
      'Saved MCP servers apply on the next CLI launch or daemon restart. Disabled entries keep their settings and secrets. Automatic ~/.runvil/mcp.json loading is disabled; point RUNVIL_MCP_CONFIG at an existing file to keep using it.',
    );
    root.append(note);

    const query = (state.query ?? '').toLowerCase();
    const items = state.mcpServers.filter((srv) => {
      if (!query) return true;
      const spec = srv.spec;
      const hay = [
        srv.name,
        spec.url ?? '',
        spec.command ?? '',
        ...(spec.header_keys ?? []),
        ...(spec.env_keys ?? []),
      ]
        .join(' ')
        .toLowerCase();
      return hay.includes(query);
    });

    if (items.length === 0) {
      const empty = el('div', 'glass-card empty-state');
      empty.textContent = state.mcpServers.length === 0
        ? 'No outbound MCP servers configured yet. Click "+ Add MCP Server" or browse the MCP Registry tab.'
        : 'No MCP servers match your filter.';
      root.append(empty);
      return;
    }

    const card = el('div', 'glass-card');
    for (const server of items) {
      card.append(renderServerRow(server));
    }
    root.append(card);
  }

  function renderServerRow(server) {
    const isOpen = expandedName === server.name;
    const isBusy = busy.has(server.name);
    const probe = probes.get(server.name) ?? null;
    const desc = statusDescriptor(server, probe);
    const row = el('div', `provider-row${isOpen ? ' is-open' : ''}`);
    row.dataset.mcpName = server.name;

    const summary = el('div', 'row-summary mcp-summary');
    const led = el('span', desc.led);
    const title = el('span', 'prov-title', server.name);
    const targetPreview = el(
      'span',
      'prov-env mcp-target-preview',
      server.spec.transport === 'remote' ? server.spec.url : server.spec.command,
    );
    const kindChip = el(
      'span',
      'chip',
      server.spec.transport === 'remote' ? 'HTTP' : 'stdio',
    );
    const stateChip = el('span', desc.chip, desc.label);
    const toggleBtn = el('button', 'button button-ghost row-toggle', isOpen ? 'Close ▴' : 'Configure ▾');
    toggleBtn.type = 'button';
    toggleBtn.setAttribute('aria-expanded', isOpen ? 'true' : 'false');
    toggleBtn.addEventListener('click', () => {
      expandedName = isOpen ? null : server.name;
      if (!isOpen && !drafts.has(server.name)) {
        drafts.set(server.name, cloneServerDraft(server));
      }
      ctx.render();
    });
    summary.append(led, title, targetPreview, kindChip, stateChip, toggleBtn);
    row.append(summary);

    if (!isOpen) {
      if (probe || server.saved_for_other_target || server.target_error || (server.warnings ?? []).length > 0) {
        const isErr = probe && probe.status !== 'valid' && probe.status !== 'valid_rate_limited';
        const msg = el('div', `probe-msg ${isErr ? 'probe-msg--err' : 'probe-msg--warn'}`);
        msg.style.margin = '0 16px 10px 40px';
        msg.textContent = desc.text;
        row.append(msg);
      }
      return row;
    }

    const drawer = el('div', 'row-drawer');
    if (!drafts.has(server.name)) {
      drafts.set(server.name, cloneServerDraft(server));
    }
    const draft = drafts.get(server.name);
    const footer = el('div', 'drawer-footer');
    const left = el('div', 'drawer-footer-left');
    const right = el('div', 'drawer-footer-right');

    const delBtn = el('button', 'button button-danger', 'Delete');
    delBtn.type = 'button';
    delBtn.disabled = isBusy;
    delBtn.addEventListener('click', () => {
      ctx.trackSave(`mcp:del:${server.name}`, async () => {
        busy.add(server.name);
        ctx.render();
        try {
          await ctx.api(`/api/mcp-servers?name=${encodeURIComponent(server.name)}`, {
            method: 'DELETE',
          });
          drafts.delete(server.name);
          probes.delete(server.name);
          if (expandedName === server.name) expandedName = null;
          await ctx.refreshStatus();
          ctx.showToast(`Removed MCP server "${server.name}".`, 'info');
        } finally {
          busy.delete(server.name);
          ctx.render();
        }
      });
    });
    left.append(delBtn);

    const toggleEnabledBtn = el(
      'button',
      'button button-outline',
      server.spec.enabled ? 'Disable' : 'Enable',
    );
    toggleEnabledBtn.type = 'button';
    toggleEnabledBtn.disabled = isBusy;
    toggleEnabledBtn.addEventListener('click', () => {
      ctx.trackSave(`mcp:toggle:${server.name}`, async () => {
        busy.add(server.name);
        ctx.render();
        try {
          await ctx.api(`/api/mcp-servers?name=${encodeURIComponent(server.name)}`, {
            method: 'PATCH',
            body: JSON.stringify({ enabled: !server.spec.enabled }),
          });
          drafts.delete(server.name);
          await ctx.refreshStatus();
          ctx.showToast(
            `${server.spec.enabled ? 'Disabled' : 'Enabled'} "${server.name}".`,
            'info',
          );
        } finally {
          busy.delete(server.name);
          ctx.render();
        }
      });
    });
    left.append(toggleEnabledBtn);

    const testBtn = el('button', 'button button-secondary', 'Test');
    testBtn.type = 'button';
    const saveBtn = el('button', 'button button-primary', isBusy ? 'Saving...' : 'Save');
    saveBtn.type = 'button';

    const syncButtons = (validation) => {
      const hasErrors = validation.errors.length > 0;
      saveBtn.disabled = isBusy || hasErrors;
      testBtn.hidden = draft.transport !== 'remote';
      testBtn.disabled = isBusy || hasErrors || !canTestDraft(draft, false);
    };

    const editor = buildEditorFields({
      draft,
      isCreate: false,
      existingNames: existingNames(),
      onMutate: () => syncButtons(editor.getValidation()),
      onClearProbe: () => {
        probes.delete(server.name);
        probeSeq.set(server.name, (probeSeq.get(server.name) ?? 0) + 1);
      },
    });
    syncButtons(editor.getValidation());

    testBtn.addEventListener('click', () => {
      busy.add(server.name);
      testBtn.disabled = true;
      testBtn.textContent = 'Testing...';
      void runVerify(
        draft,
        false,
        () => {
          const next = (probeSeq.get(server.name) ?? 0) + 1;
          probeSeq.set(server.name, next);
          return next;
        },
        (seq, outcome, error) => {
          busy.delete(server.name);
          if (seq === probeSeq.get(server.name)) {
            probes.set(server.name, outcome ?? { status: 'unreachable', message: error });
          }
          ctx.render();
        },
      );
    });

    saveBtn.addEventListener('click', () => {
      const payload = toPayload(draft, false);
      ctx.trackSave(`mcp:edit:${server.name}`, async () => {
        busy.add(server.name);
        saveBtn.disabled = true;
        try {
          await ctx.api(`/api/mcp-servers?name=${encodeURIComponent(server.name)}`, {
            method: 'PUT',
            body: JSON.stringify(payload),
          });
          drafts.delete(server.name);
          probes.delete(server.name);
          await ctx.refreshStatus();
          ctx.showToast(`Updated MCP server "${server.name}".`, 'success');
        } finally {
          busy.delete(server.name);
          ctx.render();
        }
      });
    });

    right.append(testBtn, saveBtn);
    footer.append(left, right);
    drawer.append(editor.element, footer);
    if (probe) {
      const ok = probe.status === 'valid' || probe.status === 'valid_rate_limited';
      const pMsg = el('div', `probe-msg ${ok ? 'probe-msg--warn' : 'probe-msg--err'}`);
      pMsg.style.marginLeft = '0';
      pMsg.textContent = probe.message;
      drawer.append(pMsg);
    }
    row.append(drawer);
    return row;
  }

  return {
    openMcpEditor,
    renderMcpView,
    modal,
  };
}
