(() => {
  if (globalThis.__volvoxcodeObserver) return true;
  let scheduled = false;
  globalThis.__volvoxcodeObserver = new MutationObserver(records => {
    if (scheduled || !records.some(r => {
      const e = r.target.nodeType === Node.ELEMENT_NODE ? r.target : r.target.parentElement;
      return e?.closest('[data-talvt-turn-state], [data-response-body], [data-message-author-role="assistant"], [data-message-role="assistant"], [data-assistant-markdown-root], [data-markdown-text-style="assistant-message"], [data-spacing="activity"], article, #prompt-textarea, #mobile-composer-prompt, [data-mobile-composer-prompt], button, [role="alert"], [role="status"]');
    })) return;
    scheduled = true;
    setTimeout(() => {
      scheduled = false;
      if (typeof globalThis.volvoxcodeCdpChanged === 'function') globalThis.volvoxcodeCdpChanged('{}');
    }, 50);
  });
  globalThis.__volvoxcodeObserver.observe(document.documentElement, {
    subtree: true,
    childList: true,
    characterData: true,
    attributes: true,
    attributeFilter: ['data-talvt-turn-state', 'data-message-author-role', 'data-message-role', 'data-message-complete', 'aria-busy', 'disabled', 'aria-disabled', 'aria-label', 'hidden']
  });
  return true;
})()
