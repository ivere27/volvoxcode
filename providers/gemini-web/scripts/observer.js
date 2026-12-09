// Read-only DOM mutation observer notifying Rust when response/composer state changes.
(() => {
  if (globalThis.__geminiCdpObserver) return true;

  const WATCH_SELECTOR = [
    'model-response',
    '[data-test-id="model-response"]',
    '[data-model-response-turn-id]',
    '[data-testid="chat-response-action-bar"]',
    '[data-testid="chat-thought-card"]',
    '[data-testid="chat-turn-thinking"]',
    '[data-testid*="thought"]',
    '[data-test-id*="thought"]',
    'thinking-overlay',
    'model-thoughts',
    'processing-state',
    '.response-container-header-processing-state',
    'user-query',
    '[data-test-id="user-query"]',
    'rich-textarea',
    '[data-test-id="prompt-input"]',
    'button',
    '[role="alert"]',
    '[role="status"]',
  ].join(', ');

  const ATTRIBUTE_FILTER = [
    'aria-busy',
    'data-turn-status',
    'disabled',
    'aria-disabled',
    'src',
    'aria-expanded',
    'aria-label',
    'hidden',
  ];

  let scheduled = false;
  globalThis.__geminiCdpObserver = new MutationObserver(records => {
    const relevant = records.some(record => {
      const el =
        record.target.nodeType === Node.ELEMENT_NODE
          ? record.target
          : record.target.parentElement;
      return Boolean(el?.closest(WATCH_SELECTOR));
    });
    if (scheduled || !relevant) return;
    scheduled = true;
    setTimeout(() => {
      scheduled = false;
      if (typeof globalThis.geminiCdpChanged === 'function') {
        globalThis.geminiCdpChanged('{}');
      }
    }, 50);
  });

  globalThis.__geminiCdpObserver.observe(document.documentElement, {
    subtree: true,
    childList: true,
    characterData: true,
    attributes: true,
    attributeFilter: ATTRIBUTE_FILTER,
  });
  return true;
})()
