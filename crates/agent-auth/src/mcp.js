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

function isPlainObject(value) {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

function stripCodeFence(text) {
  let out = text.replace(/^\uFEFF/, '').trim();
  if (out.startsWith('```') && out.endsWith('```')) {
    const firstNewline = out.indexOf('\n');
    if (firstNewline >= 0) {
      out = out.slice(firstNewline + 1, -3).trim();
    }
  }
  return out;
}

function stripTrailingCommas(text) {
  let out = '';
  let inString = false;
  let escape = false;
  let changed = false;
  for (let i = 0; i < text.length; i += 1) {
    const ch = text[i];
    if (inString) {
      out += ch;
      if (escape) escape = false;
      else if (ch === '\\') escape = true;
      else if (ch === '"') inString = false;
      continue;
    }
    if (ch === '"') {
      inString = true;
      out += ch;
      continue;
    }
    if (ch === ',') {
      let j = i + 1;
      while (j < text.length && /\s/.test(text[j])) j += 1;
      if (j >= text.length || text[j] === '}' || text[j] === ']') {
        changed = true;
        continue;
      }
    }
    out += ch;
  }
  return { text: out, changed };
}

function unclosedBraceCount(text) {
  let depth = 0;
  let inString = false;
  let escape = false;
  for (let i = 0; i < text.length; i += 1) {
    const ch = text[i];
    if (inString) {
      if (escape) escape = false;
      else if (ch === '\\') escape = true;
      else if (ch === '"') inString = false;
      continue;
    }
    if (ch === '"') inString = true;
    else if (ch === '{') depth += 1;
    else if (ch === '}') depth -= 1;
  }
  return depth;
}

function tryParseTolerantJson(raw) {
  const unfenced = stripCodeFence(String(raw ?? ''));
  if (!unfenced) {
    return { error: 'Paste JSON for one or more MCP servers first.' };
  }
  const stripped = stripTrailingCommas(unfenced);
  const candidates = [{ text: stripped.text, repaired: stripped.changed }];
  const addCandidate = (wrapped) => {
    const clean = stripTrailingCommas(wrapped);
    if (!candidates.some((c) => c.text === clean.text)) {
      candidates.push({ text: clean.text, repaired: true });
    }
  };
  addCandidate(`{${unfenced}}`);
  addCandidate(`{${unfenced}`);
  addCandidate(`${unfenced}}`);
  const depth = unclosedBraceCount(stripped.text);
  if (depth === 1 || depth === 2) {
    addCandidate(`${unfenced}${'}'.repeat(depth)}`);
  }
  for (const candidate of candidates) {
    try {
      const value = JSON.parse(candidate.text);
      if (!isPlainObject(value)) {
        return { error: 'Expected a JSON object with MCP server configuration.' };
      }
      return { value, repaired: candidate.repaired };
    } catch {
      // Try next tolerant wrapper.
    }
  }
  return { error: 'Could not parse JSON. Check quotes, colons, and braces.' };
}

function normalizeStringMap(obj, label) {
  if (obj === undefined || obj === null) return { rows: [], error: null };
  if (!isPlainObject(obj)) {
    return { rows: [], error: `"${label}" must be a JSON object.` };
  }
  const rows = [];
  for (const [key, val] of Object.entries(obj)) {
    if (typeof val !== 'string' && typeof val !== 'number' && typeof val !== 'boolean') {
      return { rows: [], error: `"${label}" values must be strings.` };
    }
    rows.push({
      key,
      value: String(val),
      hint: '',
      revealed: false,
      existing: false,
      description: '',
      isRequired: false,
    });
  }
  return { rows, error: null };
}

function normalizeMcpEntry(rawName, spec) {
  const name = String(rawName ?? '').trim();
  if (!isPlainObject(spec)) {
    return { name, draft: null, error: 'Entry must be a JSON object.', keys: [] };
  }
  if (typeof spec.type === 'string' && spec.type.trim().toLowerCase() === 'sse') {
    return {
      name,
      draft: null,
      error: 'Legacy SSE transport is not supported; use Streamable HTTP.',
      keys: [],
    };
  }
  const hasUrl = typeof spec.url === 'string';
  const hasCmd = typeof spec.command === 'string';
  if (hasUrl && hasCmd) {
    return {
      name,
      draft: null,
      error: 'Entry must specify either "url" or "command", not both.',
      keys: [],
    };
  }
  if (!hasUrl && !hasCmd) {
    return {
      name,
      draft: null,
      error: 'Entry must specify either a "url" or a "command".',
      keys: [],
    };
  }
  const enabled = typeof spec.enabled === 'boolean' ? spec.enabled : true;
  if (hasUrl) {
    const mapped = normalizeStringMap(spec.headers, 'headers');
    if (mapped.error) return { name, draft: null, error: mapped.error, keys: [] };
    const draft = {
      originalName: null,
      originalUrl: '',
      name,
      enabled,
      transport: 'remote',
      url: spec.url,
      command: '',
      argsText: '',
      cwd: '',
      requiresManualReview: false,
      rows: mapped.rows,
    };
    const { errors } = localDraftIssues(draft, new Set(), Boolean(name));
    return {
      name,
      draft,
      error: errors.length > 0 ? errors.join(' ') : null,
      keys: mapped.rows.map((r) => r.key.trim()).filter(Boolean),
    };
  }
  if (spec.args !== undefined && spec.args !== null) {
    if (!Array.isArray(spec.args) || spec.args.some((item) => typeof item !== 'string')) {
      return { name, draft: null, error: '"args" must be an array of strings.', keys: [] };
    }
  }
  if (spec.cwd !== undefined && spec.cwd !== null && typeof spec.cwd !== 'string') {
    return { name, draft: null, error: '"cwd" must be a string.', keys: [] };
  }
  const mapped = normalizeStringMap(spec.env, 'env');
  if (mapped.error) return { name, draft: null, error: mapped.error, keys: [] };
  const draft = {
    originalName: null,
    originalUrl: '',
    name,
    enabled,
    transport: 'local',
    url: '',
    command: spec.command,
    argsText: (spec.args ?? []).join('\n'),
    cwd: spec.cwd ?? '',
    requiresManualReview: false,
    rows: mapped.rows,
  };
  const { errors } = localDraftIssues(draft, new Set(), Boolean(name));
  return {
    name,
    draft,
    error: errors.length > 0 ? errors.join(' ') : null,
    keys: mapped.rows.map((r) => r.key.trim()).filter(Boolean),
  };
}

function parseMcpJson(raw) {
  const parsed = tryParseTolerantJson(raw);
  if (parsed.error) return { entries: [], repaired: false, error: parsed.error };
  const root = parsed.value;
  let pairs;
  if (typeof root.url === 'string' || typeof root.command === 'string') {
    pairs = [['', root]];
  } else if (isPlainObject(root.mcpServers)) {
    pairs = Object.entries(root.mcpServers);
  } else if (isPlainObject(root.servers)) {
    pairs = Object.entries(root.servers);
  } else {
    pairs = Object.entries(root);
  }
  if (pairs.length === 0) {
    return { entries: [], repaired: parsed.repaired, error: 'No MCP server entries found in that JSON.' };
  }
  const entries = pairs.map(([name, spec]) => normalizeMcpEntry(name, spec));
  return { entries, repaired: parsed.repaired, error: null };
}

function mergeDraftIntoExisting(server, pastedDraft) {
  return {
    originalName: server.name,
    originalUrl: server.spec.transport === 'remote' ? server.spec.url : '',
    name: server.name,
    enabled: pastedDraft.enabled,
    transport: pastedDraft.transport,
    url: pastedDraft.url,
    command: pastedDraft.command,
    argsText: pastedDraft.argsText,
    cwd: pastedDraft.cwd,
    requiresManualReview: false,
    rows: pastedDraft.rows.map((row) => ({ ...row })),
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

function sameStringList(a, b) {
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i += 1) {
    if (a[i] !== b[i]) return false;
  }
  return true;
}

function sameSavedKeys(rows, savedKeys) {
  const nextKeys = rows.map((r) => r.key.trim()).filter((k) => k.length > 0).sort();
  const prevKeys = [...(savedKeys ?? [])].sort();
  return sameStringList(nextKeys, prevKeys);
}

function isDraftDirty(server, draft) {
  const spec = server.spec;
  if (Boolean(draft.enabled) !== Boolean(spec.enabled)) return true;
  if (draft.transport !== spec.transport) return true;
  if (draft.rows.some((r) => r.key.trim().length > 0 && r.value.trim().length > 0)) {
    return true;
  }
  if (draft.transport === 'remote') {
    if (draft.url.trim() !== (spec.url ?? '')) return true;
    return !sameSavedKeys(draft.rows, spec.header_keys);
  }
  if (draft.command.trim() !== (spec.command ?? '')) return true;
  if (!sameStringList(splitArgsLines(draft.argsText), spec.args ?? [])) return true;
  if ((draft.cwd.trim() || null) !== (spec.cwd ?? null)) return true;
  return !sameSavedKeys(draft.rows, spec.env_keys);
}

function isProbeRelevantChange(server, draft) {
  const spec = server.spec;
  if (Boolean(draft.enabled) !== Boolean(spec.enabled)) return true;
  if (draft.transport !== spec.transport) return true;
  if (draft.transport !== 'remote') return false;
  if (draft.url.trim() !== (spec.url ?? '')) return true;
  if (draft.rows.some((r) => r.key.trim().length > 0 && r.value.trim().length > 0)) {
    return true;
  }
  return !sameSavedKeys(draft.rows, spec.header_keys);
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
    return { led: 'led led--red', chip: 'chip chip--bad', label: 'Error', text: server.target_error };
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
      const urlInp = el('input', 'url-input mcp-url-input');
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

    const addFooter = el('div', 'mcp-kv-footer');
    const addBtn = el(
      'button',
      'button button-outline mcp-kv-add',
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
    addFooter.append(addBtn);
    kvSection.append(addFooter);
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
  let pasteText = '';
  let pasteError = '';
  let pasteNotice = '';
  let pasteItems = [];
  let pasteBusy = false;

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

  function openDraftModal(draft, title, returnFocusEl = null) {
    modalReturnFocus = returnFocusEl ?? document.activeElement;
    modalReturnScroll = mainEl ? mainEl.scrollTop : 0;
    modalDraft = draft;
    modalProbe = null;
    modalProbeSeq += 1;
    modalTitle.textContent = title;
    modalProbeMsg.hidden = true;
    modalBody.textContent = '';

    const syncModalButtons = (validation) => {
      const hasErrors = validation.errors.length > 0;
      modalSaveBtn.disabled = modalBusy || hasErrors;
      modalTestBtn.hidden = modalDraft.transport !== 'remote';
      modalTestBtn.disabled = modalBusy || hasErrors || !canTestDraft(modalDraft, true);
    };

    const details = el('details', 'mcp-paste-details');
    const summary = el('summary', 'mcp-paste-summary', 'Paste JSON to fill fields');
    const inner = el('div', 'mcp-editor-fields');
    inner.style.marginBottom = '0';
    const area = el('textarea', 'mcp-textarea');
    area.rows = 3;
    area.spellcheck = false;
    area.autocomplete = 'off';
    area.placeholder = '"my-server": { "url": "https://example.test/mcp", "headers": { "Authorization": "Bearer ..." } }';
    const pasteFb = el('div', 'mcp-feedback mcp-feedback--err');
    pasteFb.hidden = true;
    const fillBtn = el('button', 'button button-outline', 'Fill fields');
    fillBtn.type = 'button';

    const editorHost = el('div');
    let currentEditor = null;
    const mountEditor = () => {
      editorHost.textContent = '';
      currentEditor = buildEditorFields({
        draft: modalDraft,
        isCreate: true,
        existingNames: existingNames(),
        onMutate: () => syncModalButtons(currentEditor.getValidation()),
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
      editorHost.append(currentEditor.element);
      syncModalButtons(currentEditor.getValidation());
    };

    fillBtn.addEventListener('click', () => {
      const result = parseMcpJson(area.value);
      if (result.error) {
        pasteFb.className = 'mcp-feedback mcp-feedback--err';
        pasteFb.textContent = result.error;
        pasteFb.hidden = false;
        return;
      }
      if (result.entries.length > 1) {
        pasteFb.className = 'mcp-feedback mcp-feedback--warn';
        pasteFb.textContent = `Found ${result.entries.length} entries. Use Paste JSON on the MCP Servers tab to import multiple.`;
        pasteFb.hidden = false;
        return;
      }
      const entry = result.entries[0];
      if (!entry.draft) {
        pasteFb.className = 'mcp-feedback mcp-feedback--err';
        pasteFb.textContent = entry.error || 'Could not read that MCP server entry.';
        pasteFb.hidden = false;
        return;
      }
      const next = entry.draft;
      modalDraft.name = next.name || modalDraft.name;
      modalDraft.enabled = next.enabled;
      modalDraft.transport = next.transport;
      modalDraft.url = next.url;
      modalDraft.command = next.command;
      modalDraft.argsText = next.argsText;
      modalDraft.cwd = next.cwd;
      modalDraft.rows = next.rows.map((r) => ({ ...r }));
      modalProbe = null;
      modalProbeSeq += 1;
      modalProbeMsg.hidden = true;
      if (modalBusy && modalTestBtn.textContent === 'Testing...') {
        modalBusy = false;
        modalTestBtn.textContent = 'Test';
      }
      details.open = false;
      area.value = '';
      pasteFb.hidden = true;
      mountEditor();
      (currentEditor.firstAttention ?? modalSaveBtn)?.focus();
    });

    inner.append(area, fillBtn, pasteFb);
    details.append(summary, inner);
    modalBody.append(details, editorHost);
    mountEditor();
    modal.hidden = false;
    (currentEditor.firstAttention ?? modalSaveBtn)?.focus();
  }

  function openMcpEditor(prefill = null, returnFocusEl = null) {
    openDraftModal(
      blankDraft(prefill),
      prefill ? 'Review & Add MCP Server' : 'Add MCP Server',
      returnFocusEl,
    );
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

  function buildPasteCard(state) {
    const card = el('div', 'glass-card mcp-paste-card');
    const head = el('div', 'mcp-paste-head');
    head.append(
      el('span', 'mcp-paste-title', 'Paste JSON'),
      el(
        'span',
        'mcp-paste-hint',
        'Accepts mcp.json, "mcpServers", one entry, or multiple entries. Tolerates a missing outer brace or trailing comma.',
      ),
    );
    const area = el('textarea', 'mcp-textarea');
    area.id = 'mcpPasteInput';
    area.rows = 3;
    area.spellcheck = false;
    area.autocomplete = 'off';
    area.placeholder = '"my-server": { "url": "https://example.test/mcp", "headers": { "Authorization": "Bearer ..." } },';
    area.value = pasteText;
    area.setAttribute('aria-label', 'Paste MCP server JSON');
    area.addEventListener('input', () => {
      pasteText = area.value;
      pasteError = '';
      const errNode = card.querySelector('#mcpPasteError');
      if (errNode) errNode.remove();
      clearBtn.hidden = !pasteText && pasteItems.length === 0 && !pasteError && !pasteNotice;
    });

    const actions = el('div', 'mcp-paste-actions');
    const parseBtn = el('button', 'button button-outline', 'Fill from JSON');
    parseBtn.type = 'button';
    parseBtn.id = 'mcpPasteParseBtn';
    parseBtn.disabled = pasteBusy;

    const clearBtn = el('button', 'button button-ghost', 'Clear');
    clearBtn.type = 'button';
    clearBtn.id = 'mcpPasteClearBtn';
    clearBtn.hidden = !pasteText && pasteItems.length === 0 && !pasteError && !pasteNotice;
    clearBtn.disabled = pasteBusy;

    clearBtn.addEventListener('click', () => {
      pasteText = '';
      pasteError = '';
      pasteNotice = '';
      pasteItems = [];
      ctx.render();
    });

    parseBtn.addEventListener('click', () => {
      const result = parseMcpJson(pasteText);
      pasteError = '';
      pasteNotice = '';
      pasteItems = [];
      if (result.error) {
        pasteError = result.error;
        ctx.render();
        return;
      }
      const existingMap = new Map(state.mcpServers.map((s) => [s.name, s]));
      if (result.entries.length === 1) {
        const entry = result.entries[0];
        if (!entry.draft) {
          pasteError = entry.error || 'Could not read that MCP server entry.';
          ctx.render();
          return;
        }
        const repairedNote = result.repaired
          ? ' Parsed with tolerance (ignored trailing comma or added missing brace).'
          : '';
        const match = entry.name ? existingMap.get(entry.name) : null;
        if (match) {
          drafts.set(match.name, mergeDraftIntoExisting(match, entry.draft));
          probes.delete(match.name);
          probeSeq.set(match.name, (probeSeq.get(match.name) ?? 0) + 1);
          expandedName = match.name;
          pasteNotice = `Loaded pasted settings into "${match.name}". Review, test, and click Save.${repairedNote}`;
          ctx.render();
          return;
        }
        pasteNotice = repairedNote.trim();
        ctx.render();
        openDraftModal(
          entry.draft,
          entry.name ? `Review & Add "${entry.name}"` : 'Add MCP Server',
          document.getElementById('mcpPasteParseBtn'),
        );
        return;
      }
      pasteItems = result.entries.map((entry) => {
        const exists = Boolean(entry.name && existingMap.has(entry.name));
        const missingName = !entry.name;
        const invalidReason = entry.error || (missingName ? 'Missing server name.' : null);
        return {
          name: entry.name,
          draft: entry.draft,
          keys: entry.keys,
          exists,
          error: invalidReason,
          selected: !invalidReason && !exists,
        };
      });
      if (result.repaired) {
        pasteNotice = 'Parsed with tolerance (ignored trailing comma or added missing brace).';
      }
      ctx.render();
    });

    actions.append(parseBtn, clearBtn);
    card.append(head, area, actions);

    if (pasteError) {
      const errBox = el('div', 'mcp-feedback mcp-feedback--err', pasteError);
      errBox.id = 'mcpPasteError';
      card.append(errBox);
    }
    if (pasteNotice) {
      const noteBox = el('div', 'mcp-feedback mcp-feedback--warn', pasteNotice);
      noteBox.id = 'mcpPasteNotice';
      card.append(noteBox);
    }

    if (pasteItems.length > 0) {
      const list = el('div', 'mcp-paste-list');
      list.id = 'mcpPastePreview';
      const importBtn = el('button', 'button button-primary');
      importBtn.type = 'button';
      importBtn.id = 'mcpPasteImportBtn';

      const syncImportLabel = () => {
        const count = pasteItems.filter((item) => item.selected && !item.error).length;
        importBtn.textContent = pasteBusy ? 'Importing...' : `Import selected (${count})`;
        importBtn.disabled = pasteBusy || count === 0;
      };

      for (const item of pasteItems) {
        const row = el('div', 'mcp-paste-row');
        const chkWrap = el('label');
        const chk = el('input');
        chk.type = 'checkbox';
        chk.checked = item.selected;
        chk.disabled = pasteBusy || Boolean(item.error);
        chk.addEventListener('change', () => {
          item.selected = chk.checked;
          syncImportLabel();
        });
        chkWrap.append(chk, el('span', '', item.name || '(unnamed)'));
        const kind = item.draft
          ? item.draft.transport === 'remote' ? 'HTTP' : 'stdio'
          : '-';
        const target = item.draft
          ? item.draft.transport === 'remote' ? item.draft.url : item.draft.command
          : '';
        const metaParts = [];
        if (target) metaParts.push(target);
        if (item.keys.length > 0) metaParts.push(`keys: ${item.keys.join(', ')}`);
        if (item.error) metaParts.push(item.error);
        const statusChip = item.error
          ? el('span', 'chip chip--bad', 'Invalid')
          : item.exists
            ? el('span', 'chip chip--warn', 'Update')
            : el('span', 'chip', 'New');
        if (item.error) statusChip.title = item.error;
        row.append(
          chkWrap,
          el('span', 'chip', kind),
          el('span', 'mcp-paste-meta', metaParts.join(' · ')),
          statusChip,
        );
        list.append(row);
      }

      importBtn.addEventListener('click', () => {
        const selected = pasteItems.filter((item) => item.selected && !item.error);
        if (selected.length === 0 || pasteBusy) return;
        ctx.trackSave('mcp:paste-import', async () => {
          pasteBusy = true;
          pasteError = '';
          pasteNotice = '';
          ctx.render();
          let imported = 0;
          const failed = [];
          const failedItems = new Set();
          try {
            for (const item of selected) {
              try {
                if (item.exists) {
                  await ctx.api(`/api/mcp-servers?name=${encodeURIComponent(item.name)}`, {
                    method: 'PUT',
                    body: JSON.stringify(toPayload(item.draft, false)),
                  });
                } else {
                  await ctx.api('/api/mcp-servers', {
                    method: 'POST',
                    body: JSON.stringify(toPayload(item.draft, true)),
                  });
                }
                imported += 1;
                drafts.delete(item.name);
                probes.delete(item.name);
              } catch (err) {
                const msg = err instanceof Error ? err.message : String(err);
                failed.push(`${item.name}: ${msg}`);
                failedItems.add(item);
                item.error = msg;
                item.selected = false;
              }
            }
            await ctx.refreshStatus();
            const selectedSet = new Set(selected);
            pasteItems = pasteItems.filter(
              (item) => !selectedSet.has(item) || failedItems.has(item),
            );
            if (failed.length === 0) {
              if (pasteItems.length === 0) pasteText = '';
              ctx.showToast(`Imported ${imported} MCP server(s).`, 'success');
            } else {
              pasteError = `Imported ${imported}, failed ${failed.length}. ${failed.join(' ')}`;
              ctx.showToast(`Imported ${imported}, failed ${failed.length}.`, 'error');
            }
          } finally {
            pasteBusy = false;
            ctx.render();
          }
        });
      });

      syncImportLabel();
      const importActions = el('div', 'mcp-paste-actions');
      importActions.append(importBtn);
      list.append(importActions);
      card.append(list);
    }

    return card;
  }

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
      empty.style.marginBottom = 'var(--space-4)';
      empty.textContent = state.mcpServers.length === 0
        ? 'No outbound MCP servers configured yet. Click "+ Add MCP Server", browse the MCP Registry tab, or paste JSON below.'
        : 'No MCP servers match your filter.';
      root.append(empty);
    } else {
      const card = el('div', 'glass-card');
      card.style.marginBottom = 'var(--space-4)';
      for (const server of items) {
        card.append(renderServerRow(server));
      }
      root.append(card);
    }
    root.append(buildPasteCard(state));
  }

  function renderServerRow(server) {
    const isOpen = expandedName === server.name;
    const isBusy = busy.has(server.name);
    const probe = probes.get(server.name) ?? null;
    const desc = statusDescriptor(server, probe);
    const row = el('div', `provider-row${isOpen ? ' is-open' : ''}`);
    row.dataset.mcpName = server.name;

    const summary = el('div', 'row-summary mcp-summary');
    summary.setAttribute('role', 'button');
    summary.tabIndex = 0;
    summary.setAttribute('aria-expanded', isOpen ? 'true' : 'false');
    const toggleRow = () => {
      expandedName = isOpen ? null : server.name;
      if (!isOpen && !drafts.has(server.name)) {
        drafts.set(server.name, cloneServerDraft(server));
      }
      ctx.render();
    };
    summary.addEventListener('click', toggleRow);
    summary.addEventListener('keydown', (e) => {
      if (e.key === 'Enter' || e.key === ' ') {
        e.preventDefault();
        toggleRow();
      }
    });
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
    summary.append(led, title, targetPreview, kindChip, stateChip);
    row.append(summary);

    if (!isOpen) {
      if (probe || server.saved_for_other_target || server.target_error || (server.warnings ?? []).length > 0) {
        const isErr = (probe && probe.status !== 'valid' && probe.status !== 'valid_rate_limited')
          || (!probe && Boolean(server.target_error));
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
    const saveBtn = el('button', 'button button-save-idle', isBusy ? 'Saving...' : 'Save');
    saveBtn.type = 'button';

    const syncButtons = (validation) => {
      const hasErrors = validation.errors.length > 0;
      const dirty = isDraftDirty(server, draft);
      saveBtn.disabled = isBusy || hasErrors || !dirty;
      saveBtn.className = `button ${dirty && !hasErrors ? 'button-primary' : 'button-save-idle'}`;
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
      const clearProbe = isProbeRelevantChange(server, draft);
      ctx.trackSave(`mcp:edit:${server.name}`, async () => {
        busy.add(server.name);
        saveBtn.disabled = true;
        try {
          await ctx.api(`/api/mcp-servers?name=${encodeURIComponent(server.name)}`, {
            method: 'PUT',
            body: JSON.stringify(payload),
          });
          drafts.delete(server.name);
          if (clearProbe) {
            probes.delete(server.name);
            probeSeq.set(server.name, (probeSeq.get(server.name) ?? 0) + 1);
          }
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
    if (server.spec.enabled && server.saved_for_other_target) {
      const sMsg = el('div', 'probe-msg probe-msg--warn', 'Stored credentials are bound to a different target and are withheld.');
      sMsg.style.marginLeft = '0';
      drawer.append(sMsg);
    }
    if (server.spec.enabled && server.target_error) {
      const eMsg = el('div', 'probe-msg probe-msg--err', server.target_error);
      eMsg.style.marginLeft = '0';
      drawer.append(eMsg);
    }
    if (server.spec.enabled && (server.warnings ?? []).length > 0) {
      const wMsg = el('div', 'probe-msg probe-msg--warn', server.warnings.join(' '));
      wMsg.style.marginLeft = '0';
      drawer.append(wMsg);
    }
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
