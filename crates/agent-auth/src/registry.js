/**
 * Read-only official MCP Registry browser view.
 * Isolated from KeyStore and startup; its only handoff is `openMcpEditor(draft, triggerEl)`.
 */

function el(tag, className, text) {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text != null) node.textContent = text;
  return node;
}

export function createRegistryController(ctx) {
  let activeQuery = '';
  let entries = [];
  let nextCursor = null;
  let skipped = 0;
  let loading = false;
  let errorMessage = '';
  let searchSeq = 0;
  let controller = null;
  let inputDraft = '';

  async function runSearch(query, cursor = null) {
    if (controller) controller.abort();
    controller = new AbortController();
    const seq = (searchSeq += 1);
    loading = true;
    errorMessage = '';
    if (!cursor) {
      activeQuery = query;
      entries = [];
      nextCursor = null;
      skipped = 0;
    }
    ctx.render();
    try {
      const params = new URLSearchParams();
      if (query) params.set('search', query);
      if (cursor) params.set('cursor', cursor);
      const res = await ctx.api(`/api/mcp-registry?${params.toString()}`, {
        method: 'GET',
        signal: AbortSignal.any([controller.signal, AbortSignal.timeout(12_000)]),
      });
      if (seq !== searchSeq) return;
      entries = cursor ? entries.concat(res.entries ?? []) : (res.entries ?? []);
      nextCursor = res.next_cursor ?? null;
      skipped = cursor ? skipped + (res.skipped ?? 0) : (res.skipped ?? 0);
    } catch (err) {
      if (err instanceof DOMException && err.name === 'AbortError') return;
      if (seq !== searchSeq) return;
      errorMessage = err instanceof Error ? err.message : String(err);
    } finally {
      if (seq === searchSeq) {
        loading = false;
        ctx.render();
      }
    }
  }

  function renderRegistryView(root) {
    const form = el('form', 'registry-search-bar');
    const lbl = el('label', 'visually-hidden', 'Search the official MCP Registry');
    lbl.htmlFor = 'registrySearchInput';
    const inp = el('input', 'url-input registry-search-input');
    inp.id = 'registrySearchInput';
    inp.type = 'search';
    inp.autocomplete = 'off';
    inp.placeholder = 'Search the official MCP Registry (e.g. github, fetch, slack)';
    inp.value = inputDraft;
    inp.addEventListener('input', () => {
      inputDraft = inp.value;
    });
    const submitBtn = el('button', 'button button-primary', loading ? 'Searching...' : 'Search');
    submitBtn.type = 'submit';
    submitBtn.disabled = loading;
    form.addEventListener('submit', (e) => {
      e.preventDefault();
      void runSearch(inputDraft.trim(), null);
    });
    form.append(lbl, inp, submitBtn);
    root.append(form);

    const disclaimer = el(
      'p',
      'mcp-note',
      'Listings come from the official MCP Registry and identify a publisher, not an endorsement. Browsing sends only your search text. Nothing is saved or executed until you review and save.',
    );
    root.append(disclaimer);

    if (errorMessage) {
      const errCard = el('div', 'glass-card mcp-banner mcp-banner--err');
      errCard.append(el('span', '', errorMessage));
      const retry = el('button', 'button button-outline', 'Retry');
      retry.type = 'button';
      retry.addEventListener('click', () => void runSearch(activeQuery, null));
      errCard.append(retry);
      root.append(errCard);
    }

    if (loading && entries.length === 0) {
      root.append(el('div', 'glass-card empty-state', 'Searching registry.modelcontextprotocol.io...'));
      return;
    }

    if (!loading && entries.length === 0 && !errorMessage) {
      const text = activeQuery
        ? `No active listings matched "${activeQuery}".`
        : 'Enter a keyword above and click Search to browse active latest MCP Registry listings.';
      root.append(el('div', 'glass-card empty-state', text));
      return;
    }

    const list = el('div', 'registry-list');
    for (const entry of entries) {
      list.append(renderEntryCard(entry));
    }
    root.append(list);

    if (skipped > 0) {
      root.append(el('p', 'mcp-note', `Skipped ${skipped} inactive, older, or malformed listing(s).`));
    }

    if (nextCursor) {
      const moreBtn = el('button', 'button button-outline', loading ? 'Loading...' : 'Load more');
      moreBtn.type = 'button';
      moreBtn.disabled = loading;
      moreBtn.addEventListener('click', () => void runSearch(activeQuery, nextCursor));
      root.append(moreBtn);
    }
  }

  function renderEntryCard(entry) {
    const card = el('article', 'glass-card registry-card');
    const head = el('div', 'registry-card-head');
    const titleWrap = el('div', 'registry-title-wrap');
    titleWrap.append(el('h3', 'registry-entry-title', entry.title ?? entry.name));
    titleWrap.append(el('code', 'prov-env', entry.name));
    const versionChip = el('span', 'chip chip-mono', `v${entry.version}`);
    head.append(titleWrap, versionChip);
    card.append(head);

    if (entry.description) {
      card.append(el('p', 'registry-desc', entry.description));
    }

    const links = el('div', 'registry-links');
    if (entry.website_url) {
      const site = el('a', 'drawer-link', 'Website (opens in a new tab)');
      site.href = entry.website_url;
      site.target = '_blank';
      site.rel = 'noopener noreferrer';
      links.append(site);
    }
    if (entry.repository_url) {
      const repo = el('a', 'drawer-link', 'Repository (opens in a new tab)');
      repo.href = entry.repository_url;
      repo.target = '_blank';
      repo.rel = 'noopener noreferrer';
      links.append(repo);
    }
    if (links.childNodes.length > 0) card.append(links);

    const choicesBox = el('div', 'registry-choices');
    for (const choice of entry.choices ?? []) {
      const row = el('div', 'registry-choice-row');
      const info = el('div', 'registry-choice-info');
      info.append(el('span', 'chip', choice.label));
      if (choice.detail) info.append(el('code', 'prov-env mcp-target-preview', choice.detail));
      if (choice.unsupported_reason) {
        info.append(el('span', 'registry-choice-note', choice.unsupported_reason));
      }
      row.append(info);
      if (choice.draft) {
        const addBtn = el('button', 'button button-primary', 'Review & Add');
        addBtn.type = 'button';
        addBtn.addEventListener('click', () => ctx.openMcpEditor(choice.draft, addBtn));
        row.append(addBtn);
      } else {
        row.append(el('span', 'chip', 'Manual setup'));
      }
      choicesBox.append(row);
    }
    card.append(choicesBox);
    return card;
  }

  return { renderRegistryView };
}
