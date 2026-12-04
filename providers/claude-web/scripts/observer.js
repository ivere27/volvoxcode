(() => {
  if (globalThis.__volvoxcodeObserver) return true;
  let scheduled = false;
  globalThis.__volvoxcodeObserver = new MutationObserver(records => {
    if (scheduled || !records.some(r => {
      const e = r.target.nodeType === Node.ELEMENT_NODE ? r.target : r.target.parentElement;
      return e?.closest('[data-testid="assistant-message"], [data-cds="AssistantMessage"], [data-testid="TurnStatus"], [data-cds="TurnStatus"], .standard-markdown, .progressive-markdown, .prose, .font-claude-response, .font-claude-message, [data-is-streaming], .ProseMirror, button, [role="alert"], [role="status"]');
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
    attributeFilter: ['data-is-streaming', 'data-state', 'aria-busy', 'disabled', 'aria-disabled', 'aria-label', 'hidden']
  });
  return true;
})()
