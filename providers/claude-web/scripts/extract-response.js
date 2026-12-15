(() => {
  const visible = el => !!el && el.getClientRects().length > 0 && !el.closest('[hidden],[aria-hidden="true"]');
  const resps = [...document.querySelectorAll(
    '[data-testid="assistant-message"], div.font-claude-response, div.font-claude-message, [data-is-streaming]'
  )];
  const last = resps.length ? resps[resps.length - 1] : null;
  const stopBtn = [...document.querySelectorAll(
    'button[data-testid="chat-input-stop"], button[data-testid="stop-button"]'
  )].find(visible);
  const streaming = Boolean(stopBtn) || Boolean(last && (
    last.getAttribute('data-is-streaming') === 'true' ||
    last.closest('[data-is-streaming="true"]') ||
    last.querySelector('[data-is-streaming="true"]')
  ));
  const actionContainer = last?.closest('[data-reply-scope], [data-testid="assistant-message"]') || last?.parentElement || last;
  const hasActionBar = Boolean(!streaming && actionContainer && actionContainer.querySelector(
    'button[data-testid="action-bar-copy"], button[data-testid="action-bar-retry"], button[data-testid="action-bar-read-aloud"]'
  ));
  const verification = (document.title || '').toLowerCase().includes('just a moment') ||
    [...document.querySelectorAll('iframe[src*="challenges.cloudflare.com"], #cf-turnstile')].some(visible);

  function serializeNode(node, depth = 0) {
    if (!node) return '';
    if (node.nodeType === Node.TEXT_NODE) return node.nodeValue || '';
    if (node.nodeType !== Node.ELEMENT_NODE) return '';
    const tag = node.tagName.toLowerCase();
    if (
      tag === 'button' ||
      tag === 'style' ||
      tag === 'script' ||
      node.classList?.contains('sr-only') ||
      node.getAttribute?.('data-testid') === 'TurnStatus' ||
      node.getAttribute?.('data-cds') === 'TurnStatus'
    ) return '';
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
  let thinking = false;
  if (last) {
    const turnStatusSel = '[data-testid="TurnStatus"], [data-cds="TurnStatus"]';
    const contentEls = [...last.querySelectorAll('.standard-markdown, .progressive-markdown, .prose')]
      .filter(el => !el.closest(turnStatusSel))
      .filter((el, _, arr) => !arr.some(other => other !== el && other.contains(el)));
    if (contentEls.length) {
      text = contentEls
        .map(el => serializeNode(el))
        .join('\n\n')
        .replace(/\n{3,}/g, '\n\n')
        .trim();
    } else if (!last.matches('[data-testid="assistant-message"], [data-cds="AssistantMessage"]')) {
      text = serializeNode(last).replace(/\n{3,}/g, '\n\n').trim();
    }
    const turnStatuses = [...last.querySelectorAll(turnStatusSel)];
    const activeTs = [...turnStatuses].reverse().find(el => el.getAttribute('data-state') !== 'done') || null;
    const ts = activeTs || (turnStatuses.length ? turnStatuses[turnStatuses.length - 1] : null);
    const tsActive = Boolean(activeTs);
    thinking = !hasActionBar && streaming && (!text || tsActive);
    if (ts && (thinking || !text)) {
      const raw = (ts.innerText || ts.textContent || '').trim();
      thinkingLen = raw.length;
      const visibleStatuses = [...ts.querySelectorAll('[role="status"]')].filter(visible);
      const statusEl = visibleStatuses.length ? visibleStatuses[visibleStatuses.length - 1] : null;
      const statusText = (statusEl ? (statusEl.innerText || statusEl.textContent || '') : '')
        .replace(/[\uE000-\uF8FF]/g, '')
        .replace(/\s+/g, ' ')
        .trim();
      if (statusText) {
        thinkingText = statusText.slice(-120);
      } else {
        const lines = raw
          .split('\n')
          .map(s => s.replace(/[\uE000-\uF8FF]/g, '').replace(/\s+/g, ' ').trim())
          .filter(Boolean);
        thinkingText = (lines[lines.length - 1] || '').slice(-120);
      }
    }
  }
  const modePill = ([...document.querySelectorAll('button[data-testid="model-selector-dropdown"]')].find(visible) || document.querySelector('button[data-testid="model-selector-dropdown"]'))?.textContent?.trim() || null;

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
