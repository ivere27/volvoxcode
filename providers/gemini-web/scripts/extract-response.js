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
    ].join(', '),
    modeButton: '[data-test-id="bard-mode-menu-button"]',
    media: [
      '[data-testid="image-media-container"] img',
      '[data-stream-block*="ImageGenerationOutput"] img',
    ].join(', '),
    verification: 'iframe[src*="recaptcha"][src*="bframe"], iframe[src*="challenge"], #captcha, form[action*="/sorry"]',
  };

  // ---------------------------------------------------------------------------
  // 2. Shared pure DOM helpers
  // ---------------------------------------------------------------------------
  const joinSelectors = (...parts) => parts.filter(Boolean).join(', ');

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

  const textFromFiberProps = props => {
    if (!props || typeof props !== 'object') return '';
    return (
      textFromModelResponse(props.modelResponse) ||
      textFromModelResponse(props.aboveNotice?.props?.modelResponse) ||
      textFromModelResponse(props.belowNotice?.props?.modelResponse) ||
      ''
    );
  };

  const extractModelResponseText = body => {
    if (!body) return '';
    try {
      const fiberKey = Object.keys(body).find(k => k.startsWith('__reactFiber$'));
      if (!fiberKey) return '';
      const root = body[fiberKey];
      if (!root) return '';

      // Direct child fibers (e.g. content/notice renderer receiving `modelResponse`).
      let child = root.child;
      for (let i = 0; i < 6 && child; i++, child = child.sibling) {
        const text = textFromFiberProps(child.memoizedProps);
        if (text) return text;
      }

      // Ancestor fibers up to the turn container (e.g. `aboveNotice.props.modelResponse`).
      let ancestor = root;
      for (let depth = 0; depth < 8 && ancestor; depth++, ancestor = ancestor.return) {
        const text = textFromFiberProps(ancestor.memoizedProps);
        if (text) return text;
      }
    } catch {}
    return '';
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
      codeContent: 'pre code[data-test-id="code-content"], pre code[data-testid="code-content"], pre code, code',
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
      ].join(', '),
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
      const codeEl = el.querySelector(selectors.codeContent);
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
    editor: joinSelectors(ISLAND_SELECTORS.editor, LEGACY.selectors.editor),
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

  const messageBody = last
    ? ([...last.querySelectorAll(SELECTORS.messageBody)]
        .find(el => !el.closest(SELECTORS.thoughts)) || null)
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
  const fiberText = isLegacyTurn ? '' : extractModelResponseText(messageBody).trim();
  const text =
    fiberText ||
    LEGACY.extractText(last, messageBody, {
      hasActionBar,
      hasMedia,
      isStreaming,
      thoughtsSelector: SELECTORS.thoughts,
    });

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

  const edEl = document.querySelector(SELECTORS.editor);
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
