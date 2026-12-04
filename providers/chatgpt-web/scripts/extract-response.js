(() => {
  const visible = el => !!el && el.getClientRects().length > 0 && !el.closest('[hidden],[aria-hidden="true"]');
  const resps = [...document.querySelectorAll('[data-talvt-turn-state], [data-response-body], [data-message-author-role="assistant"], [data-message-role="assistant"]')]
    .filter(el => el.hasAttribute('data-talvt-turn-state') || !el.closest('[data-talvt-turn-state]'))
    .filter((el, _, arr) => !arr.some(other => other !== el && other.contains(el)));
  const last = resps.length ? resps[resps.length - 1] : null;
  const stopBtn = [...document.querySelectorAll('button[data-testid="stop-button"]')].find(visible) ||
    [...document.querySelectorAll('form[data-chatgpt-composer] button[type="button"]:has(svg.icon-primary-action > path), form[data-mobile-composer] button[aria-label*="Stop" i], button[aria-label="Stop streaming" i], button[aria-label="Stop generating" i]')].find(visible);
  const turn = last?.closest('[data-talvt-turn-state], article, [data-message-role="assistant"]') || last?.parentElement || last;
  const turnState = turn?.getAttribute?.('data-talvt-turn-state') || '';
  const hasCompleteAttr = Boolean(
    last &&
    last.hasAttribute('data-message-complete') &&
    last.getAttribute('data-message-complete') !== 'false'
  );
  const unauthIncomplete = Boolean(last && last.hasAttribute('data-message-role') && !hasCompleteAttr);
  const streaming = Boolean(stopBtn) ||
    Boolean(turnState && turnState !== 'complete') ||
    unauthIncomplete ||
    Boolean(last && last.querySelector('.result-streaming, [aria-busy="true"]'));
  const hasActionBar = Boolean(!streaming && turn && (
    turnState === 'complete' ||
    hasCompleteAttr ||
    turn.querySelector(
      'button[data-testid="copy-turn-action-button"], button[data-testid="good-response-turn-action-button"], [data-assistant-message-actions], button[data-copy-message]'
    )
  ));
  const verification = (document.title || '').toLowerCase().includes('just a moment') ||
    [...document.querySelectorAll('iframe[src*="challenges.cloudflare.com"], #cf-turnstile')].some(visible);

  function serializeNode(node, depth = 0) {
    if (!node) return '';
    if (node.nodeType === Node.TEXT_NODE) return node.nodeValue || '';
    if (node.nodeType !== Node.ELEMENT_NODE) return '';
    const tag = node.tagName.toLowerCase();
    if (tag === 'button' || tag === 'style' || tag === 'script') return '';
    if (tag === 'pre') {
      const codeEl = node.querySelector('code');
      const cls = (codeEl?.className || '') + ' ' + (node.className || '');
      const m = cls.match(/language-([a-z0-9_+-]+)/i);
      const lang = m ? m[1].toLowerCase() : '';
      const code = (codeEl ? codeEl.textContent : node.textContent) || '';
      return '\n```' + lang + '\n' + code.replace(/\n+$/, '') + '\n```\n\n';
    }
    if (tag === 'code') return '`' + (node.textContent || '') + '`';
    if (tag === 'br') return '\n';
    if (tag === 'hr') return '\n---\n\n';
    if (tag === 'table') {
      const trs = [...node.querySelectorAll('tr')];
      if (!trs.length) return '';
      const out = [];
      trs.forEach((tr, rowIdx) => {
        const cellEls = [...tr.children].filter(c => c.tagName === 'TH' || c.tagName === 'TD');
        if (!cellEls.length) return;
        const cells = cellEls.map(c => serializeNode(c, depth).replace(/\s*\n+\s*/g, ' ').trim().replace(/\|/g, '\\|'));
        out.push('| ' + cells.join(' | ') + ' |');
        if (rowIdx === 0) out.push('| ' + cellEls.map(() => '---').join(' | ') + ' |');
      });
      return out.length ? '\n' + out.join('\n') + '\n\n' : '';
    }
    let inner = '';
    if (tag === 'ul' || tag === 'ol') {
      let idx = 1;
      for (const child of node.children) {
        if (child.tagName.toLowerCase() === 'li') {
          const indent = '  '.repeat(depth);
          const prefix = tag === 'ol' ? `${idx++}. ` : '- ';
          let liText = '';
          for (const c of child.childNodes) liText += serializeNode(c, depth + 1);
          inner += indent + prefix + liText.trim().replace(/\n{2,}/g, '\n' + indent + '  ') + '\n';
        }
      }
      return inner + (depth === 0 ? '\n' : '');
    }
    for (const c of node.childNodes) inner += serializeNode(c, depth);
    if (/^h[1-6]$/.test(tag)) return '\n' + '#'.repeat(Number(tag[1])) + ' ' + inner.trim() + '\n\n';
    if (tag === 'p') {
      const t = inner.trim();
      return t ? t + '\n\n' : '';
    }
    if (tag === 'strong' || tag === 'b') return inner ? `**${inner}**` : '';
    if (tag === 'em' || tag === 'i') return inner ? `*${inner}*` : '';
    if (tag === 'a') {
      const href = node.getAttribute('href') || '';
      const label = inner.trim();
      if (href && label) {
        const md = `[${label}](${href})`;
        return node.closest('table') ? md.replace(/\|/g, '\\|') : md;
      }
      return inner;
    }
    if (tag === 'blockquote') {
      const lines = inner.trim().split('\n').map(l => '> ' + l).join('\n');
      return lines ? '\n' + lines + '\n\n' : '';
    }
    return inner;
  }

  let text = '';
  let thinkingText = '';
  let thinkingLen = 0;
  if (last) {
    const mdSelector = '[data-assistant-markdown-root], [data-assistant-markdown], [data-markdown-text-style="assistant-message"], [data-dil-response], .markdown, .prose';
    const bodyEls = last.hasAttribute('data-response-body')
      ? [last]
      : [...last.querySelectorAll('[data-response-body]')];
    const visibleBodies = bodyEls.filter(el => visible(el) && !el.closest('[data-spacing="item"]'));
    const targetBodies = visibleBodies.length ? visibleBodies : bodyEls.filter(visible);
    if (targetBodies.length) {
      text = targetBodies
        .map(b => serializeNode(b.querySelector(mdSelector) || b))
        .join('\n\n')
        .replace(/\n{3,}/g, '\n\n')
        .trim();
    } else {
      const mdEls = [...last.querySelectorAll(mdSelector)]
        .filter(el => visible(el) && !el.closest('[data-spacing="item"]'))
        .filter((el, _, arr) => !arr.some(other => other !== el && other.contains(el)));
      if (mdEls.length) {
        text = mdEls
          .map(el => serializeNode(el))
          .join('\n\n')
          .replace(/\n{3,}/g, '\n\n')
          .trim();
      } else if (!last.hasAttribute('data-talvt-turn-state')) {
        text = serializeNode(last).replace(/\n{3,}/g, '\n\n').trim();
      }
    }
    if (!text && streaming) {
      const act = last.querySelector('[data-spacing="activity"], [data-testid*="thought" i]');
      if (act) {
        const raw = (act.innerText || act.textContent || '').trim();
        thinkingLen = raw.length;
        const lines = raw.split('\n').map(s => s.replace(/\s+/g, ' ').trim()).filter(Boolean);
        thinkingText = (lines[lines.length - 1] || '').slice(-120);
      }
    }
  }
  const thinking = !hasActionBar && streaming && !text;
  const thinkBtn = [...document.querySelectorAll('button[aria-pressed]')].filter(visible)
    .find(b =>
      !!b.querySelector('use[href*="brain" i], svg[data-icon*="brain" i]') ||
      /\bthink\b/i.test(b.getAttribute('aria-label') || '') ||
      /^(think|reason)$/i.test((b.innerText || '').trim())
    );
  const modePill = [...document.querySelectorAll('button[data-testid="model-switcher-dropdown-button"], button[aria-label*="Model selector" i]')].find(visible)?.textContent?.trim() ||
    (thinkBtn ? (thinkBtn.getAttribute('aria-pressed') === 'true' ? 'Auto (Think)' : 'Auto') : null);

  return {
    respCount: resps.length,
    text,
    hasStop: streaming,
    ariaBusy: streaming ? 'true' : '',
    thinking,
    thinkingText,
    thinkingLen,
    hasActionBar,
    verification,
    mediaReady: false,
    modePill,
    url: location.origin + location.pathname
  };
})()
