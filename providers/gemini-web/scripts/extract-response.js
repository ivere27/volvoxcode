// Gemini Web response extractor (100% read-only).
//
// Primary path: Island UI (<section data-test-id="model-response">) extracts raw
// Markdown directly from the turn's React fiber `modelResponse` object so UI
// widget changes (tree views, code viewers, tables, custom blocks) never corrupt
// or truncate the extracted text.
//
// Fallback path: Legacy Angular UI (<model-response><message-content>) is
// isolated inside the `LEGACY` module below so it can be cleanly removed once
// the Island UI rollout completes across all environments.
(() => {
  // ---------------------------------------------------------------------------
  // 1. Declarative Island DOM selectors (primary)
  // ---------------------------------------------------------------------------
  const ISLAND_SELECTORS = {
    responses: '[data-test-id="model-response"]',
    userQueries: '[data-test-id="user-query"]',
    messageBody: '[data-model-response-turn-id]',
    actionBar: [
      '[data-testid="chat-response-action-bar"]',
      '[data-testid="response-copy-button"]',
      '[data-testid="response-thumbs-up-button"]',
      '[data-testid="response-regenerate-button"]',
    ].join(', '),
    thoughts: '[data-testid="chat-thought-card"], [data-testid="chat-turn-thinking"]',
    thoughtsHeader: '[role="status"]',
    busyIndicator: '[aria-busy="true"], [role="progressbar"]',
    stopButton: '[data-test-id="stop-button"]',
    editor: [
      '[data-test-id="prompt-input"][contenteditable="true"]',
      '[data-lexical-editor="true"][contenteditable="true"]',
    ],
    modeButton: '[data-test-id="bard-mode-menu-button"]',
    media: [
      '[data-testid="image-media-container"] img',
      '[data-stream-block*="ImageGenerationOutput"] img',
    ].join(', '),
    sources: [
      'sources-carousel-inline a[href]',
      'source-inline-chip a[href]',
      'source-footnote a[href]',
      '.sources-list a[href]',
      '[data-testid="sources-panel"] a[href]',
      '[data-testid="sources-list"] a[href]',
      '[data-testid^="source-"] a[href]',
      '[data-testid^="sources-"] a[href]',
      '[data-testid$="-source"] a[href]',
      '[data-testid$="-sources"] a[href]',
      '[data-test-id="sources-panel"] a[href]',
      '[data-test-id="sources-list"] a[href]',
      '[data-test-id^="source-"] a[href]',
      '[data-test-id^="sources-"] a[href]',
      '[data-test-id$="-source"] a[href]',
      '[data-test-id$="-sources"] a[href]',
      '[data-testid*="citation"] a[href]',
      '[data-test-id*="citation"] a[href]',
      '[data-testid*="grounding"] a[href]',
      '[data-test-id*="grounding"] a[href]',
      'a[data-testid^="source-"][href]',
      'a[data-test-id^="source-"][href]',
      'a[data-testid*="citation"][href]',
      'a[data-test-id*="citation"][href]',
    ].join(', '),
    verification: 'iframe[src*="recaptcha"][src*="bframe"], iframe[src*="challenge"], #captcha, form[action*="/sorry"]',
  };

  // ---------------------------------------------------------------------------
  // 2. Shared pure DOM helpers
  // ---------------------------------------------------------------------------
  const joinSelectors = (...parts) => parts.filter(Boolean).join(', ');
  const queryFirst = (root, selectors) => {
    if (!root) return null;
    const candidates = [...root.querySelectorAll(selectors.join(', '))];
    if (candidates.length <= 1) return candidates[0] || null;
    for (const selector of selectors) {
      const match = candidates.find(el => el.matches(selector));
      if (match) return match;
    }
    return candidates[0] || null;
  };

  const isVisible = el => {
    if (!el || !el.isConnected || el.getClientRects().length === 0) return false;
    if (el.closest('[data-closed], [hidden]')) return false;
    const style = getComputedStyle(el);
    if (style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') {
      return false;
    }
    return typeof el.checkVisibility === 'function'
      ? el.checkVisibility({ checkOpacity: true, checkVisibilityCSS: true })
      : true;
  };

  const visibleText = el => {
    if (!el) return '';
    let out = '';
    const walk = node => {
      if (node.nodeType === Node.TEXT_NODE) {
        out += node.nodeValue || '';
        return;
      }
      if (node.nodeType !== Node.ELEMENT_NODE) return;
      if (node.tagName === 'MAT-ICON' || node.getAttribute('aria-hidden') === 'true' || node.hidden) {
        return;
      }
      for (const child of node.childNodes) walk(child);
    };
    walk(el);
    return out.replace(/\s+/g, ' ').trim();
  };

  const thoughtTextOf = el => {
    if (!el) return '';
    let out = '';
    const walk = node => {
      if (node.nodeType === Node.TEXT_NODE) {
        out += node.nodeValue || '';
        return;
      }
      if (node.nodeType !== Node.ELEMENT_NODE) return;
      if (node.tagName === 'MAT-ICON' || node.getAttribute('aria-hidden') === 'true' || node.hidden) {
        return;
      }
      if (node.tagName === 'BR') {
        out += '\n';
        return;
      }
      for (const child of node.childNodes) walk(child);
      if (/^(P|DIV|LI|H[1-6])$/.test(node.tagName)) out += '\n';
    };
    walk(el);
    return out.trim();
  };

  // ---------------------------------------------------------------------------
  // 3. Island React fiber raw Markdown extraction (O(1) shallow property reads)
  // ---------------------------------------------------------------------------
  const textFromModelResponse = mr => {
    if (!mr || typeof mr !== 'object') return '';
    if (typeof mr.markdownResponse === 'string' && mr.markdownResponse) return mr.markdownResponse;
    if (typeof mr.markdownResponse?.text === 'string' && mr.markdownResponse.text) {
      return mr.markdownResponse.text;
    }
    if (typeof mr.markdownResponse?.markdown === 'string' && mr.markdownResponse.markdown) {
      return mr.markdownResponse.markdown;
    }
    if (typeof mr.textResponse?.text === 'string' && mr.textResponse.text) {
      return mr.textResponse.text;
    }
    if (typeof mr.text === 'string' && mr.text) return mr.text;
    return '';
  };

  const entryFromModelResponse = mr => {
    const text = textFromModelResponse(mr);
    return text ? { text, mr } : null;
  };

  const entryFromTurnResponse = resp => {
    if (!resp || typeof resp !== 'object') return null;
    const direct = entryFromModelResponse(resp.modelResponse);
    if (direct) return direct;
    const list = resp.modelResponses;
    if (!Array.isArray(list) || !list.length) return null;
    const selectedId = typeof resp.selectedResponseId === 'string' ? resp.selectedResponseId : '';
    if (selectedId) {
      const matched = list.find(mr => mr && mr.responseId === selectedId);
      const entry = entryFromModelResponse(matched);
      if (entry) return entry;
    }
    for (const mr of list) {
      const entry = entryFromModelResponse(mr);
      if (entry) return entry;
    }
    return null;
  };

  const entryFromFiberProps = props => {
    if (!props || typeof props !== 'object') return null;
    return (
      entryFromModelResponse(props.modelResponse) ||
      entryFromModelResponse(props.aboveNotice?.props?.modelResponse) ||
      entryFromModelResponse(props.belowNotice?.props?.modelResponse) ||
      entryFromTurnResponse(props.response) ||
      null
    );
  };

  const entryFromFiberHooks = fiber => {
    let hook = fiber?.memoizedState;
    for (let i = 0; i < 24 && hook; i++, hook = hook.next) {
      const val = hook.memoizedState;
      if (!val || typeof val !== 'object') continue;
      for (const candidate of [val.snapshot?.data, val.data, val.current, val]) {
        if (!candidate || typeof candidate !== 'object') continue;
        const entry =
          entryFromTurnResponse(candidate.response) ||
          entryFromTurnResponse(candidate) ||
          entryFromModelResponse(candidate);
        if (entry) return entry;
      }
    }
    return null;
  };

  const extractModelResponse = body => {
    if (!body) return { text: '', mr: null };
    try {
      const fiberKey = Object.keys(body).find(k => k.startsWith('__reactFiber$'));
      if (!fiberKey) return { text: '', mr: null };
      const root = body[fiberKey];
      if (!root) return { text: '', mr: null };

      // Direct child fibers (e.g. content/notice renderer receiving `modelResponse`).
      let child = root.child;
      for (let i = 0; i < 6 && child; i++, child = child.sibling) {
        const entry = entryFromFiberProps(child.memoizedProps) || entryFromFiberHooks(child);
        if (entry) return entry;
      }

      // Ancestor fibers up to the turn container (e.g. `aboveNotice.props.modelResponse`
      // or Relay `useFragment` hook snapshot containing `response.modelResponses`).
      let ancestor = root;
      for (let depth = 0; depth < 8 && ancestor; depth++, ancestor = ancestor.return) {
        const entry =
          entryFromFiberProps(ancestor.memoizedProps) || entryFromFiberHooks(ancestor);
        if (entry) return entry;
      }
    } catch {}
    return { text: '', mr: null };
  };

  // ---------------------------------------------------------------------------
  // 3b. Citation normalization (`[cite: 7, 8]` -> `[7, 8]`) & Sources extraction
  // ---------------------------------------------------------------------------
  const findClosingBackticks = (line, from, ticks) => {
    let pos = from;
    while (pos < line.length) {
      if (line[pos] === '`') {
        let run = 0;
        while (pos + run < line.length && line[pos + run] === '`') run++;
        if (run === ticks) return pos;
        pos += run;
        continue;
      }
      pos++;
    }
    return -1;
  };

  const normalizeInlineCitations = (line, citedIndices) => {
    let out = '';
    let i = 0;
    while (i < line.length) {
      if (line[i] === '`') {
        let ticks = 0;
        while (i + ticks < line.length && line[i + ticks] === '`') ticks++;
        const close = findClosingBackticks(line, i + ticks, ticks);
        if (close !== -1) {
          out += line.slice(i, close + ticks);
          i = close + ticks;
          continue;
        }
        out += line.slice(i, i + ticks);
        i += ticks;
        continue;
      }
      if (line[i] === '[') {
        const match = line.slice(i).match(/^\[cite:\s*(\d+(?:\s*,\s*\d+)*)\s*\]/i);
        if (match) {
          const nums = match[1]
            .split(',')
            .map(s => Number(s.trim()))
            .filter(n => Number.isInteger(n) && n > 0);
          if (nums.length) {
            for (const n of nums) citedIndices.add(n);
            out += `[${nums.join(', ')}]`;
            i += match[0].length;
            continue;
          }
        }
      }
      out += line[i++];
    }
    return out;
  };

  const normalizeCitations = text => {
    const citedIndices = new Set();
    if (!text || !/\[cite:/i.test(text)) {
      return { text, citedIndices };
    }
    const lines = text.split('\n');
    let fenceChar = '';
    let fenceLen = 0;
    const out = lines.map(line => {
      const trimmed = line.replace(/^ {0,3}/, '');
      const first = trimmed[0] || '';
      if (first === '`' || first === '~') {
        let count = 0;
        while (count < trimmed.length && trimmed[count] === first) count++;
        if (count >= 3) {
          const rest = trimmed.slice(count);
          if (!fenceChar) {
            if (!(first === '`' && rest.includes('`'))) {
              fenceChar = first;
              fenceLen = count;
              return line;
            }
          } else if (first === fenceChar && count >= fenceLen && rest.trim() === '') {
            fenceChar = '';
            fenceLen = 0;
            return line;
          }
        }
      }
      if (fenceChar) return line;
      return normalizeInlineCitations(line, citedIndices);
    });
    return { text: out.join('\n'), citedIndices };
  };

  const SOURCE_ARRAY_KEYS = new Set([
    'citationSources',
    'citations',
    'groundingChunks',
    'sources',
    'webSources',
    'searchResults',
    'references',
    'attributions',
    'supportingSources',
    'inlineCitations',
    'sourceList',
    'urls',
  ]);

  const SOURCE_CONTAINER_KEYS = new Set([
    'citationMetadata',
    'groundingMetadata',
    'metadata',
    'grounding',
    'urlContextMetadata',
    'markdownResponse',
    'textResponse',
    'candidate',
    'candidates',
    'response',
    'searchMetadata',
  ]);

  const FIBER_SKIP_KEYS = new Set([
    'return',
    'child',
    'sibling',
    'stateNode',
    '_owner',
    'alternate',
    'memoizedState',
    'updateQueue',
  ]);

  const extractSourceEntry = item => {
    if (!item || typeof item !== 'object') return null;
    const urlCandidates = [
      item.url,
      item.uri,
      item.href,
      item.link,
      item.web?.uri,
      item.web?.url,
      item.source?.url,
      item.source?.uri,
      item.retrievedContext?.uri,
    ];
    const url = urlCandidates.find(v => typeof v === 'string' && /^https?:\/\//i.test(v.trim()))?.trim() || '';
    if (!url) return null;
    const titleCandidates = [
      item.title,
      item.label,
      item.name,
      item.siteName,
      item.web?.title,
      item.source?.title,
      item.retrievedContext?.title,
      item.domain,
    ];
    const title = (titleCandidates.find(v => typeof v === 'string' && v.trim()) || '')
      .replace(/\s+/g, ' ')
      .trim();
    const indexCandidates = [item.index, item.citationIndex, item.sourceIndex, item.number];
    const explicitIndex = indexCandidates.find(n => typeof n === 'number' && Number.isInteger(n) && n >= 0);
    return {
      explicitIndex: explicitIndex !== undefined ? explicitIndex : null,
      title,
      url,
    };
  };

  const collectSourcesFromObject = (root, citedIndices) => {
    if (!root || typeof root !== 'object') return [];
    const groups = [];
    const visited = new WeakSet();
    let budget = 200;

    const visit = (node, depth) => {
      if (!node || typeof node !== 'object' || depth > 6 || budget <= 0 || visited.has(node)) {
        return;
      }
      visited.add(node);
      budget--;

      if (Array.isArray(node)) {
        const direct = [];
        node.forEach((item, idx) => {
          const entry = extractSourceEntry(item);
          if (entry) direct.push({ entry, idx });
          else if (item && typeof item === 'object') visit(item, depth + 1);
        });
        if (direct.length) {
          const hasZeroBased = direct.some(d => d.entry.explicitIndex === 0);
          const offset = hasZeroBased ? 1 : 0;
          groups.push(
            direct.map(({ entry, idx }) => ({
              index: entry.explicitIndex !== null ? entry.explicitIndex + offset : idx + 1,
              title: entry.title,
              url: entry.url,
            }))
          );
        }
        return;
      }

      for (const key of Object.keys(node)) {
        if (FIBER_SKIP_KEYS.has(key) || key.startsWith('__react')) continue;
        const val = node[key];
        if (!val || typeof val !== 'object') continue;
        if (SOURCE_CONTAINER_KEYS.has(key) || SOURCE_ARRAY_KEYS.has(key)) {
          visit(val, depth + 1);
        }
      }
    };

    visit(root, 0);
    if (!groups.length) return [];
    if (citedIndices && citedIndices.size > 0) {
      let best = groups[0];
      let bestMatches = -1;
      for (const group of groups) {
        const matchedIndices = new Set();
        for (const s of group) {
          if (s.index !== null && citedIndices.has(s.index)) {
            matchedIndices.add(s.index);
          }
        }
        if (matchedIndices.size > bestMatches) {
          bestMatches = matchedIndices.size;
          best = group;
        }
      }
      return best;
    }
    return groups[0];
  };

  const collectDomSources = (turn, thoughtsSelector, bodyText, allowGeneralFallback) => {
    if (!turn) return [];
    const collectFromLinks = (links, skipBodyUrls) => {
      const out = [];
      for (const a of links) {
        if (thoughtsSelector && a.closest(thoughtsSelector)) continue;
        if (a.closest(ISLAND_SELECTORS.actionBar)) continue;
        if (a.closest('code-block, [data-testid="code-block"], pre, [data-testid*="source-code"], [data-test-id*="source-code"]')) {
          continue;
        }
        const href = (a.getAttribute('href') || '').trim();
        if (!/^https?:\/\//i.test(href)) continue;
        if (skipBodyUrls && bodyText.includes(href)) continue;
        const label = visibleText(a) || (a.getAttribute('aria-label') || '').replace(/\s+/g, ' ').trim();
        out.push({ index: null, title: label, url: href });
      }
      return out;
    };

    const explicit = collectFromLinks(turn.querySelectorAll(ISLAND_SELECTORS.sources), false);
    if (explicit.length || !allowGeneralFallback) return explicit;
    return collectFromLinks(turn.querySelectorAll('a[href]'), true);
  };

  const formatSourcesBlock = (sources, citedIndices) => {
    if (!sources.length) return '';

    let selected = sources.filter(s => s && s.url);
    if (!selected.length) return '';

    if (citedIndices && citedIndices.size > 0) {
      const matched = selected
        .filter(s => s.index !== null && citedIndices.has(s.index))
        .sort((a, b) => a.index - b.index);
      if (matched.length) {
        selected = matched;
      }
    }

    const unique = [];
    const byUrl = new Map();
    for (const s of selected) {
      const existing = byUrl.get(s.url);
      if (existing) {
        if (s.index !== null && !existing.indices.includes(s.index)) {
          existing.indices.push(s.index);
        }
        if (!existing.title && s.title) {
          existing.title = s.title;
        }
        continue;
      }
      const entry = {
        indices: s.index !== null ? [s.index] : [],
        title: s.title || '',
        url: s.url,
      };
      byUrl.set(s.url, entry);
      unique.push(entry);
    }
    if (!unique.length) return '';

    const lines = unique.map(s => {
      if (s.indices.length > 1) s.indices.sort((a, b) => a - b);
      const prefix = s.indices.length ? `[${s.indices.join(', ')}] ` : '';
      return s.title && s.title !== s.url
        ? `- ${prefix}${s.title} - ${s.url}`
        : `- ${prefix}${s.url}`;
    });
    return '\n\nSources:\n' + lines.join('\n');
  };

  // ===========================================================================
  // 4. LEGACY ANGULAR FALLBACK (delete this block + its call sites post-rollout)
  // ===========================================================================
  const LEGACY = (() => {
    const selectors = {
      responses: 'model-response',
      userQueries: 'user-query',
      messageBody: 'message-content, .markdown',
      codeBlock: 'code-block, [data-testid="code-block"]',
      codeLanguage: '.code-block-decoration span, [data-suppress-highlight-to-ask] span',
      codeContent: [
        'pre code[data-test-id="code-content"]',
        'pre code[data-testid="code-content"]',
        'pre code',
        'code',
      ],
      thoughts: [
        '[data-testid*="thought"]',
        'thinking-overlay',
        'model-thoughts',
        '[data-test-id="model-thoughts"]',
        '[data-test-id*="thought"]',
        '.thoughts-container',
        '.thoughts-wrapper',
        '.thinking-process',
        'processing-state',
        '.response-container-header-processing-state',
      ].join(', '),
      thoughtsHeader: [
        '[data-test-id="thoughts-header-button"]',
        'button.thoughts-header-button',
        '.thoughts-header',
        '.thought-header',
        '.thoughts-header-text',
        '.thinking-status',
        '.thinking-indicator',
      ].join(', '),
      busyIndicator: 'mat-progress-spinner, .loading, .thinking-indicator, .spinner',
      editor: [
        'rich-textarea [contenteditable="true"]',
        'div.ql-editor[contenteditable="true"]',
      ],
      modePill: '[data-test-id="logo-pill-label-container"]',
      sources: 'sources-carousel-inline a[href], source-inline-chip a[href], source-footnote a[href], .sources-list a[href]',
      media: [
        'generated-image img',
        '.image-container img',
        'img[src*="googleusercontent"]',
        'img[src*="blob:"]',
        'response-element img',
        'img',
      ].join(', '),
      pendingChip: 'uploader-file-preview',
    };

    const isLegacyTurn = turn => Boolean(turn && turn.tagName === 'MODEL-RESPONSE');

    const hasIcon = (root, ...names) => {
      if (!root) return false;
      for (const name of names) {
        if (root.querySelector(`mat-icon[fonticon="${name}"], mat-icon[data-mat-icon-name="${name}"]`)) {
          return true;
        }
      }
      for (const span of root.querySelectorAll('span[aria-hidden="true"]')) {
        if (names.includes((span.textContent || '').trim())) return true;
      }
      return false;
    };

    const findStopButton = () =>
      [...document.querySelectorAll('button')].find(btn => isVisible(btn) && hasIcon(btn, 'stop')) || null;

    const hasActionBar = turn =>
      Boolean(
        turn &&
        [...turn.querySelectorAll('button')].some(
          btn => !btn.closest(selectors.codeBlock) && hasIcon(btn, 'content_copy', 'copy', 'refresh', 'thumb_up')
        )
      );

    const mediaElements = turn =>
      turn
        ? [...turn.querySelectorAll(selectors.media)].filter(img => {
            const cls = (img.className || '').toLowerCase();
            if (cls.includes('avatar')) return false;
            const w = img.naturalWidth || img.width || 0;
            const h = img.naturalHeight || img.height || 0;
            if (w > 0 && w < 48 && h > 0 && h < 48) return false;
            return Boolean(img.currentSrc || img.src);
          })
        : [];

    const pendingChipCount = () => document.querySelectorAll(selectors.pendingChip).length;

    const modePill = modeBtn => {
      if (!modeBtn) return '';
      const pill = modeBtn.querySelector(selectors.modePill);
      return pill ? visibleText(pill) : '';
    };

    const isSkippedChrome = (node, tag) =>
      tag === 'sources-carousel-inline' ||
      tag === 'source-inline-chip' ||
      tag === 'source-footnote' ||
      tag === 'button' ||
      node.getAttribute('aria-hidden') === 'true' ||
      node.hasAttribute('data-hide-from-message-actions') ||
      node.getAttribute('data-testid') === 'chat-response-action-bar' ||
      node.getAttribute('data-testid') === 'chat-thought-card' ||
      node.getAttribute('data-testid') === 'chat-turn-thinking' ||
      node.getAttribute('role') === 'toolbar' ||
      node.getAttribute('role') === 'status' ||
      Boolean(node.classList && (
        node.classList.contains('code-block-decoration') ||
        node.classList.contains('table-footer') ||
        node.classList.contains('buttons') ||
        node.classList.contains('hide-from-message-actions') ||
        node.classList.contains('source-inline-chip-container') ||
        node.classList.contains('cdk-visually-hidden')
      ));

    const INLINE_TAGS = new Set([
      'span', 'b', 'strong', 'i', 'em', 'code', 'a', 'br', 'bdi', 'bdo',
      'small', 'mark', 'sub', 'sup', 'u', 's', 'del', 'ins', 'abbr', 'time',
    ]);

    function wrapDelimiter(text, marker) {
      const match = text.match(/^(\s*)([\s\S]*?)(\s*)$/);
      if (!match || !match[2]) return text;
      return match[1] + marker + match[2] + marker + match[3];
    }

    function renderCodeAndPlain(runs) {
      let out = '';
      for (let i = 0; i < runs.length; ) {
        if (runs[i].code) {
          let combined = '';
          while (i < runs.length && runs[i].code) combined += runs[i++].text;
          out += '`' + combined + '`';
        } else {
          out += runs[i++].text;
        }
      }
      return out;
    }

    function renderItalicRuns(runs) {
      let out = '';
      for (let i = 0; i < runs.length; ) {
        if (runs[i].italic) {
          const group = [];
          while (i < runs.length && runs[i].italic) group.push(runs[i++]);
          out += wrapDelimiter(renderCodeAndPlain(group), '*');
        } else {
          const group = [];
          while (i < runs.length && !runs[i].italic) group.push(runs[i++]);
          out += renderCodeAndPlain(group);
        }
      }
      return out;
    }

    function renderBoldRuns(runs) {
      let out = '';
      for (let i = 0; i < runs.length; ) {
        if (runs[i].bold) {
          const group = [];
          while (i < runs.length && runs[i].bold) group.push(runs[i++]);
          out += wrapDelimiter(renderItalicRuns(group), '**');
        } else {
          const group = [];
          while (i < runs.length && !runs[i].bold) group.push(runs[i++]);
          out += renderItalicRuns(group);
        }
      }
      return out;
    }

    function renderInlineRuns(runs) {
      let out = '';
      for (let i = 0; i < runs.length; ) {
        const href = runs[i].href;
        if (href) {
          const group = [];
          while (i < runs.length && runs[i].href === href) group.push(runs[i++]);
          const formatted = renderBoldRuns(group);
          const match = formatted.match(/^(\s*)([\s\S]*?)(\s*)$/);
          const lead = match ? match[1] : '';
          const core = match ? match[2] : formatted.trim();
          const trail = match ? match[3] : '';
          if (/^https?:\/\//i.test(href) && core && core !== href) {
            out += `${lead}[${core}](${href})${trail}`;
          } else {
            out += formatted || href;
          }
        } else {
          const group = [];
          while (i < runs.length && !runs[i].href) group.push(runs[i++]);
          out += renderBoldRuns(group);
        }
      }
      return out;
    }

    function serializeCodeBlock(el) {
      let labelLang = '';
      for (const span of el.querySelectorAll(selectors.codeLanguage)) {
        if (span.closest('button, [aria-hidden="true"]') || span.getAttribute('aria-hidden') === 'true') {
          continue;
        }
        const text = visibleText(span);
        if (text) {
          labelLang = text;
          break;
        }
      }
      const regionLang = el.querySelector('[role="region"][aria-label]')?.getAttribute('aria-label') || '';
      const lang = (labelLang || regionLang).trim().toLowerCase();
      const codeEl = queryFirst(el, selectors.codeContent);
      const code = codeEl ? (codeEl.textContent || '').replace(/\n+$/, '') : '';
      return '\n```' + lang + '\n' + code + '\n```\n\n';
    }

    function extractText(turn, body, { hasActionBar: actionBarPresent, hasMedia, isStreaming, thoughtsSelector }) {
      if (!body) return '';

      function serializeTable(node, listDepth) {
        const rows = [...node.querySelectorAll('tr')];
        if (!rows.length) return '';
        const lines = [];
        rows.forEach((tr, rowIdx) => {
          const cells = [...tr.children].filter(cell => {
            const tag = cell.tagName ? cell.tagName.toLowerCase() : '';
            return tag === 'th' || tag === 'td';
          });
          if (!cells.length) return;
          const rendered = cells.map(cell =>
            serializeNode(cell, listDepth)
              .replace(/\s*\n+\s*/g, ' ')
              .trim()
              .replace(/\|/g, '\\|')
          );
          lines.push('| ' + rendered.join(' | ') + ' |');
          if (rowIdx === 0) {
            const delims = cells.map(cell => {
              const align = (cell.getAttribute('align') || cell.style?.textAlign || '').toLowerCase();
              if (align === 'center') return ':---:';
              if (align === 'right') return '---:';
              return '---';
            });
            lines.push('| ' + delims.join(' | ') + ' |');
          }
        });
        return lines.length ? '\n' + lines.join('\n') + '\n\n' : '';
      }

      function serializeChildren(parent, listDepth) {
        let out = '';
        let runs = [];
        const flush = () => {
          if (runs.length) {
            out += renderInlineRuns(runs);
            runs = [];
          }
        };
        const collect = (node, style) => {
          if (!node) return;
          if (node.nodeType === Node.TEXT_NODE) {
            const value = node.nodeValue || '';
            if (value) runs.push({ text: value, ...style });
            return;
          }
          if (node.nodeType !== Node.ELEMENT_NODE) return;
          const tag = node.tagName.toLowerCase();
          if (isSkippedChrome(node, tag)) return;
          if (tag === 'code-block' || node.getAttribute('data-testid') === 'code-block' || !INLINE_TAGS.has(tag)) {
            flush();
            out += serializeNode(node, listDepth);
            return;
          }
          if (tag === 'br') {
            runs.push({ text: '\n', bold: false, italic: false, code: false, href: '' });
            return;
          }
          if (tag === 'code') {
            const value = node.textContent || '';
            if (value) runs.push({ text: value, ...style, code: true });
            return;
          }
          const nextStyle = {
            bold: style.bold || tag === 'strong' || tag === 'b',
            italic: style.italic || tag === 'em' || tag === 'i',
            code: style.code,
            href: tag === 'a' ? (node.getAttribute('href') || '') : style.href,
          };
          if (tag === 'a' && !node.childNodes.length && nextStyle.href) {
            runs.push({ text: '', ...nextStyle });
            return;
          }
          for (const child of node.childNodes) collect(child, nextStyle);
        };
        const baseStyle = { bold: false, italic: false, code: false, href: '' };
        for (const child of parent.childNodes) collect(child, baseStyle);
        flush();
        return out;
      }

      function serializeNode(node, listDepth = 0) {
        if (!node) return '';
        if (node.nodeType === Node.TEXT_NODE) return node.nodeValue || '';
        if (node.nodeType !== Node.ELEMENT_NODE) return '';
        const tag = node.tagName.toLowerCase();

        if (tag === 'code-block' || node.getAttribute('data-testid') === 'code-block') {
          return serializeCodeBlock(node);
        }
        if (isSkippedChrome(node, tag)) {
          return '';
        }
        if (tag === 'pre') {
          const codeEl = node.querySelector('code');
          const langMatch = codeEl?.className?.match(/\blanguage-([a-z0-9_+-]+)/i);
          const lang = langMatch ? langMatch[1].toLowerCase() : '';
          const code = (codeEl ? codeEl.textContent : node.textContent) || '';
          return '\n```' + lang + '\n' + code.replace(/\n+$/, '') + '\n```\n\n';
        }
        if (tag === 'code') return '`' + (node.textContent || '') + '`';
        if (tag === 'br') return '\n';
        if (tag === 'hr') return '\n---\n\n';
        if (tag === 'table') return serializeTable(node, listDepth);

        if (tag === 'ul' || tag === 'ol') {
          let inner = '';
          let idx = 1;
          for (const child of node.children) {
            if (child.tagName && child.tagName.toLowerCase() === 'li') {
              const prefix = tag === 'ol' ? `${idx++}. ` : '- ';
              const indent = '  '.repeat(listDepth);
              const itemText = serializeChildren(child, listDepth + 1);
              inner += indent + prefix + itemText.trim() + '\n';
            }
          }
          return inner + (listDepth === 0 ? '\n' : '');
        }

        const inner = serializeChildren(node, listDepth);

        if (/^h[1-6]$/.test(tag)) {
          return '#'.repeat(Number(tag[1])) + ' ' + inner.trim() + '\n\n';
        }
        if (tag === 'p') {
          let trimmed = inner.trim();
          if (isStreaming && trimmed && !node.querySelector('table')) {
            // Hold back incomplete raw Markdown table rows while streaming until
            // the structured <table> mounts so emitted lines stay stable.
            const lines = trimmed.split('\n');
            while (lines.length && /^\s*\|/.test(lines[lines.length - 1])) {
              lines.pop();
            }
            trimmed = lines.join('\n').trim();
          }
          return trimmed ? trimmed + '\n\n' : '';
        }
        if (tag === 'blockquote') {
          return inner.trim().split('\n').map(line => '> ' + line).join('\n') + '\n\n';
        }
        if (tag === 'strong' || tag === 'b') return wrapDelimiter(inner, '**');
        if (tag === 'em' || tag === 'i') return wrapDelimiter(inner, '*');
        if (tag === 'a') {
          const href = node.getAttribute('href') || '';
          const txt = inner.trim();
          if (href && /^https?:\/\//i.test(href) && txt && txt !== href) {
            return `[${txt}](${href})`;
          }
          return txt || href;
        }
        return inner;
      }

      let text = serializeNode(body).replace(/\n{3,}/g, '\n\n').trim();
      if (!text && !hasMedia) {
        let fallback = '';
        const walkFallback = node => {
          if (node.nodeType === Node.TEXT_NODE) {
            fallback += node.nodeValue || '';
            return;
          }
          if (node.nodeType !== Node.ELEMENT_NODE) return;
          const tag = node.tagName.toLowerCase();
          if (tag === 'mat-icon' || node.hidden || isSkippedChrome(node, tag)) return;
          for (const child of node.childNodes) walkFallback(child);
        };
        walkFallback(body);
        text = fallback.replace(/\s+/g, ' ').trim();
      }
      if (turn && actionBarPresent && text) {
        const seen = new Set();
        const sources = [];
        for (const a of turn.querySelectorAll(selectors.sources)) {
          if (thoughtsSelector && a.closest(thoughtsSelector)) continue;
          const href = (a.getAttribute('href') || '').trim();
          if (!/^https?:\/\//i.test(href) || seen.has(href)) continue;
          seen.add(href);
          const label = (a.innerText || a.textContent || a.getAttribute('aria-label') || '')
            .replace(/\s+/g, ' ')
            .trim();
          sources.push(label && label !== href ? `- [${label}](${href})` : `- ${href}`);
        }
        if (sources.length) {
          text += '\n\nSources:\n' + sources.join('\n');
        }
      }
      return text;
    }

    return {
      selectors,
      isLegacyTurn,
      findStopButton,
      hasActionBar,
      mediaElements,
      pendingChipCount,
      modePill,
      extractText,
    };
  })();
  // ===========================================================================
  // END LEGACY ANGULAR FALLBACK
  // ===========================================================================

  // ---------------------------------------------------------------------------
  // 5. Turn & state discovery
  // ---------------------------------------------------------------------------
  const SELECTORS = {
    responses: joinSelectors(ISLAND_SELECTORS.responses, LEGACY.selectors.responses),
    userQueries: joinSelectors(ISLAND_SELECTORS.userQueries, LEGACY.selectors.userQueries),
    messageBody: joinSelectors(ISLAND_SELECTORS.messageBody, LEGACY.selectors.messageBody),
    thoughts: joinSelectors(ISLAND_SELECTORS.thoughts, LEGACY.selectors.thoughts),
    thoughtsHeader: joinSelectors(ISLAND_SELECTORS.thoughtsHeader, LEGACY.selectors.thoughtsHeader),
    busyIndicator: joinSelectors(ISLAND_SELECTORS.busyIndicator, LEGACY.selectors.busyIndicator),
    editor: [...ISLAND_SELECTORS.editor, ...LEGACY.selectors.editor],
  };

  const responses = [...document.querySelectorAll(SELECTORS.responses)];
  const last = responses.length ? responses[responses.length - 1] : null;
  const isLegacyTurn = LEGACY.isLegacyTurn(last);
  const stopBtn =
    [...document.querySelectorAll(ISLAND_SELECTORS.stopButton)].find(isVisible) ||
    LEGACY.findStopButton();

  const thoughtCandidates = [];
  if (last) {
    for (const el of last.querySelectorAll(SELECTORS.thoughts)) {
      thoughtCandidates.push(el);
    }
  }
  for (const el of document.querySelectorAll(SELECTORS.thoughts)) {
    const owner = el.closest(SELECTORS.responses);
    const relevant = owner
      ? owner === last
      : (!last || Boolean(last.compareDocumentPosition(el) & Node.DOCUMENT_POSITION_FOLLOWING));
    if (relevant && !thoughtCandidates.includes(el)) {
      thoughtCandidates.push(el);
    }
  }
  const thoughtsEl =
    thoughtCandidates.find(el => thoughtTextOf(el).length > 0) || thoughtCandidates[0] || null;

  const messageBodySelector = isLegacyTurn
    ? LEGACY.selectors.messageBody
    : ISLAND_SELECTORS.messageBody;
  const messageBody = last
    ? ([...last.querySelectorAll(messageBodySelector)]
        .find(el => !el.closest(SELECTORS.thoughts)) ||
       [...last.querySelectorAll(SELECTORS.messageBody)]
        .find(el => !el.closest(SELECTORS.thoughts)) ||
       null)
    : null;

  const turnStatus = last ? (last.getAttribute('data-turn-status') || '') : '';
  const rawAriaBusy = messageBody ? (messageBody.getAttribute('aria-busy') || '') : '';
  const ariaBusy =
    rawAriaBusy === 'true' || turnStatus === 'pending' || turnStatus === 'streaming'
      ? 'true'
      : (rawAriaBusy || (turnStatus === 'settled' ? 'false' : ''));

  const hasActionBar = Boolean(
    last && (
      last.querySelector(ISLAND_SELECTORS.actionBar) ||
      (isLegacyTurn && LEGACY.hasActionBar(last))
    )
  );

  // ---------------------------------------------------------------------------
  // 6. Assemble response text, thinking summary, and media status
  // ---------------------------------------------------------------------------
  const mediaEls = last
    ? (isLegacyTurn
        ? LEGACY.mediaElements(last)
        : [...last.querySelectorAll(ISLAND_SELECTORS.media)].filter(img => {
            const w = img.naturalWidth || img.width || 0;
            const h = img.naturalHeight || img.height || 0;
            if (w > 0 && w < 48 && h > 0 && h < 48) return false;
            return Boolean(img.currentSrc || img.src);
          }))
    : [];
  const hasMedia = mediaEls.length > 0;
  const mediaReady = hasMedia && mediaEls.every(img => img.complete && img.naturalWidth > 0);

  const isStreaming = Boolean(stopBtn) || ariaBusy === 'true';
  const fiberEntry = isLegacyTurn ? { text: '', mr: null } : extractModelResponse(messageBody);
  const fiberText = fiberEntry.text.trim();
  let text =
    fiberText ||
    LEGACY.extractText(last, messageBody, {
      hasActionBar,
      hasMedia,
      isStreaming,
      thoughtsSelector: SELECTORS.thoughts,
    });
  if (fiberText) {
    const normalized = normalizeCitations(text);
    text = normalized.text;
    if (hasActionBar && !isStreaming && text) {
      const fiberSources = collectSourcesFromObject(fiberEntry.mr, normalized.citedIndices);
      const sources = fiberSources.length
        ? fiberSources
        : collectDomSources(last, SELECTORS.thoughts, text, normalized.citedIndices.size > 0);
      const sourcesBlock = formatSourcesBlock(sources, normalized.citedIndices);
      if (sourcesBlock && !text.includes('\n\nSources:\n')) {
        text += sourcesBlock;
      }
    }
  }

  const thoughtsTextRaw = thoughtsEl ? thoughtTextOf(thoughtsEl) : '';
  const thoughtsScope = thoughtsEl || last;
  const thoughtsHeaderEl = thoughtsScope ? thoughtsScope.querySelector(SELECTORS.thoughtsHeader) : null;
  const thoughtsHeader = thoughtsHeaderEl
    ? (visibleText(thoughtsHeaderEl) || (thoughtsHeaderEl.getAttribute('aria-label') || '').trim().replace(/\s+/g, ' '))
    : '';
  const busyScope = last || thoughtsEl;
  const busyIndicator = busyScope ? busyScope.querySelector(SELECTORS.busyIndicator) : null;
  const verification =
    location.pathname.startsWith('/sorry') || Boolean(document.querySelector(ISLAND_SELECTORS.verification));

  const thinking = !hasActionBar && (
    Boolean(thoughtsEl && !text) ||
    Boolean(thoughtsEl && thoughtsEl.getAttribute('aria-busy') === 'true') ||
    Boolean(stopBtn && !text) ||
    Boolean(busyIndicator && !text)
  );

  const thoughtLines = thoughtsTextRaw
    .split('\n')
    .map(s => s.replace(/\s+/g, ' ').trim())
    .filter(Boolean);
  const latestThoughtLine = thoughtLines.length ? thoughtLines[thoughtLines.length - 1] : '';
  let thinkingText = '';
  if (latestThoughtLine && latestThoughtLine !== thoughtsHeader) {
    thinkingText = latestThoughtLine;
  } else if (thoughtsHeader) {
    thinkingText = thoughtsHeader;
  } else if (latestThoughtLine) {
    thinkingText = latestThoughtLine;
  } else if (thinking) {
    thinkingText = 'Thinking...';
  }
  if (thinkingText.length > 120) {
    thinkingText = thinkingText.slice(thinkingText.length - 120);
  }

  const edEl = queryFirst(document, SELECTORS.editor);
  const editorTextLen = edEl ? (edEl.innerText || '').trim().length : 0;
  const userCount = document.querySelectorAll(SELECTORS.userQueries).length;
  const composerForm = edEl?.closest('form') || null;
  const pendingChipCount =
    LEGACY.pendingChipCount() +
    (composerForm
      ? [...composerForm.querySelectorAll('ul > li')].filter(
          li =>
            isVisible(li) &&
            !li.closest('[contenteditable="true"], [role="menu"], [role="listbox"]') &&
            !li.parentElement?.closest('li')
        ).length
      : 0);

  const modeBtn = document.querySelector(ISLAND_SELECTORS.modeButton);
  const modePill = modeBtn ? (LEGACY.modePill(modeBtn) || visibleText(modeBtn)) : '';

  return {
    url: location.href,
    verification,
    respCount: responses.length,
    userCount,
    pendingChipCount,
    hasStop: Boolean(stopBtn),
    ariaBusy,
    hasActionBar,
    hasMedia,
    mediaReady,
    editorTextLen,
    modePill,
    thinking,
    thinkingText,
    thinkingLen: thoughtsTextRaw.length,
    text,
  };
})()
