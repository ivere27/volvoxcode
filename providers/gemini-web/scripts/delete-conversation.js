// Scoped conversation deletion adapter.
// Destructive controls are strictly scoped to an exact recorded conversation link.
// The cleanup worker reuses one maintenance page for successive deletions.
(args => {
  const INTERACTIVE_SELECTOR = 'button, [role="menuitem"], [role="button"], a[href]';
  const MAX_TRIGGER_RETRIES = 3;

  const COMMON = {
    verification: [
      'iframe[src*="recaptcha"][src*="bframe"]',
      'iframe[src*="challenge"]',
      '#captcha',
      'form[action*="/sorry"]',
    ],
    searchChatsButton: [
      '[data-test-id="search-chats-button"] button',
      'button[data-test-id="search-chats-button"]',
      'button[aria-label="Search chats"]',
      '[data-test-id="search-chats-button"]',
    ],
    sideNavOpen: ['[data-test-id="side-nav-open-button"]'],
    sideNavSparkle: ['[data-test-id="side-nav-sparkle-button"]'],
    confirmAction: [
      '[data-test-id="confirm-button"]',
      '[data-test-id="confirm-delete-button"]',
      '[data-test-id="delete-button"]',
      '.confirm-button',
      '.delete-button',
      'message-dialog gem-button[cdkfocusinitial] button[jslog^="186009;"]',
    ],
    menuSelector: '[role="menu"]',
    dialogSelector: '[role="dialog"], [role="alertdialog"]',
  };

  const VARIANTS = {
    island: {
      sidebarContainer: ['[data-test-id="side-nav"]'],
      conversationRows: ['[data-test-id="side-nav"] [data-test-id="conversation"]'],
      rowActionsTrigger: [
        'button[data-test-id="actions-menu-button"]',
        '[data-test-id="actions-menu-button"] button',
        '[data-test-id="actions-menu-button"]',
      ],
      deleteAction: [
        '[data-test-id="delete-button"]',
        '[data-test-id="delete-conversation-button"]',
      ],
      confirmAction: COMMON.confirmAction,
      menuSelector: COMMON.menuSelector,
      dialogSelector: COMMON.dialogSelector,
      scrollerMode: 'overflow',
    },
    'angular-lm': {
      sidebarContainer: [
        '[data-test-id="side-nav"]',
        'conversations-list[data-test-id="all-conversations"]',
      ],
      conversationRows: [
        '[data-test-id="side-nav"] gem-nav-list-item[data-test-id="conversation"]',
        '[data-test-id="side-nav"] [data-test-id="conversation"]',
        'conversations-list [data-test-id="conversation"]',
      ],
      rowActionsTrigger: [
        'gem-icon-button[data-test-id="actions-menu-button"] button.mat-mdc-menu-trigger',
        '[data-test-id="actions-menu-button"] button.mat-mdc-menu-trigger',
        '[data-test-id="actions-menu-button"] button',
        'button[data-test-id="actions-menu-button"]',
        '[data-test-id="actions-menu-button"]',
      ],
      deleteAction: [
        'button[data-test-id="delete-button"]',
        '[data-test-id="delete-button"]',
        '[data-test-id="delete-conversation-button"]',
      ],
      confirmAction: COMMON.confirmAction,
      menuSelector: COMMON.menuSelector,
      dialogSelector: COMMON.dialogSelector,
      scrollerMode: 'overflow',
    },
    'angular-legacy': {
      sidebarContainer: ['conversations-list[data-test-id="all-conversations"]'],
      conversationRows: [
        'conversations-list [data-test-id="conversation"]',
        '[data-test-id="all-conversations"] [data-test-id="conversation"]',
      ],
      rowActionsTrigger: [
        '[data-test-id="actions-menu-button"] button',
        'button[data-test-id="actions-menu-button"]',
        '[data-test-id="actions-menu-button"]',
        '[data-test-id="conversation-menu-button"] button',
        '[data-test-id="conversation-menu-button"]',
        '.conversation-menu-button',
      ],
      deleteAction: [
        '[data-test-id="delete-button"]',
        '[data-test-id="delete-conversation-button"]',
      ],
      confirmAction: COMMON.confirmAction,
      menuSelector: COMMON.menuSelector,
      dialogSelector: COMMON.dialogSelector,
      scrollerMode: 'infinite-scroller',
    },
    unknown: {
      sidebarContainer: [
        '[data-test-id="side-nav"]',
        'conversations-list[data-test-id="all-conversations"]',
      ],
      conversationRows: [
        '[data-test-id="side-nav"] [data-test-id="conversation"]',
        'conversations-list [data-test-id="conversation"]',
        '[data-test-id="all-conversations"] [data-test-id="conversation"]',
      ],
      rowActionsTrigger: [
        '[data-test-id="actions-menu-button"] button',
        'button[data-test-id="actions-menu-button"]',
        '[data-test-id="actions-menu-button"]',
        '[data-test-id="conversation-menu-button"] button',
        '[data-test-id="conversation-menu-button"]',
        '.conversation-menu-button',
      ],
      deleteAction: [
        '[data-test-id="delete-button"]',
        '[data-test-id="delete-conversation-button"]',
      ],
      confirmAction: COMMON.confirmAction,
      menuSelector: COMMON.menuSelector,
      dialogSelector: COMMON.dialogSelector,
      scrollerMode: 'overflow',
    },
  };

  const hasNgMarker = () => {
    const candidates = [
      document.documentElement,
      document.body,
      document.querySelector('[data-test-id="side-nav"]'),
      document.querySelector('[data-test-id="conversation"]'),
      document.querySelector('app-root, bard-sidenav, conversations-list, model-response'),
    ];
    for (const el of candidates) {
      if (!el || !el.attributes) continue;
      for (const attr of el.attributes) {
        if (attr.name.startsWith('_ngcontent-') || attr.name.startsWith('_nghost-')) return true;
      }
    }
    return false;
  };

  // Both Island and Angular Material/lm render `[data-test-id="side-nav"]`,
  // so check `angular-lm` and `angular-legacy` markers before falling back to `island`.
  const detectVariant = () => {
    if (
      document.querySelector(
        'gem-nav-list-item, [theme="lm"], .lm-enabled, [data-test-id="side-nav"] gem-icon-button, [data-test-id="side-nav"] [data-conversation-id], [data-test-id="side-nav"] .mat-mdc-menu-trigger'
      )
    ) {
      return 'angular-lm';
    }
    if (
      document.querySelector('conversations-list[data-test-id="all-conversations"], conversations-list, infinite-scroller') ||
      hasNgMarker()
    ) {
      return 'angular-legacy';
    }
    if (
      document.querySelector('[data-test-id="side-nav"], [data-closed][role="menu"], [data-open][role="menu"]')
    ) {
      return 'island';
    }
    return 'unknown';
  };

  const isVisible = el => {
    if (!el || !el.isConnected || el.getClientRects().length === 0) return false;
    // Base UI keeps dismissed menus mounted with [data-closed] and opacity: 0.
    if (el.closest('[data-closed], [hidden]')) return false;
    const style = getComputedStyle(el);
    if (style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') {
      return false;
    }
    return typeof el.checkVisibility === 'function'
      ? el.checkVisibility({ checkOpacity: true, checkVisibilityCSS: true })
      : true;
  };

  const normalizeInteractive = el => {
    if (!el) return null;
    if (el.matches(INTERACTIVE_SELECTOR)) return el;
    const inner = [...el.querySelectorAll(INTERACTIVE_SELECTOR)];
    if (inner.length === 1) return inner[0];
    if (inner.length > 1) return null;
    return el;
  };

  const expandInteractive = el => {
    if (!el) return [];
    if (el.matches(INTERACTIVE_SELECTOR)) return [el];
    const inner = [...el.querySelectorAll(INTERACTIVE_SELECTOR)];
    return inner.length ? inner : [el];
  };

  const queryFirst = (root, selectors, { predicate = null, normalize = true } = {}) => {
    if (!root) return null;
    const list = Array.isArray(selectors) ? selectors : [selectors];
    for (const selector of list) {
      for (const match of root.querySelectorAll(selector)) {
        const candidate = normalize ? normalizeInteractive(match) : match;
        if (!candidate) continue;
        if (!predicate || predicate(candidate)) return candidate;
      }
    }
    return null;
  };

  const queryAllUnique = (root, selectors) => {
    if (!root) return [];
    const list = Array.isArray(selectors) ? selectors : [selectors];
    const out = [];
    const seen = new Set();
    for (const selector of list) {
      for (const el of root.querySelectorAll(selector)) {
        if (!seen.has(el)) {
          seen.add(el);
          out.push(el);
        }
      }
    }
    return out;
  };

  const findVisible = (root, selectors) => queryAllUnique(root, selectors).filter(isVisible);

  // Normalize wrapper elements to interactive controls while keeping multiple
  // distinct descendants separate so destructive actions stay fail-closed.
  const findVisibleInteractive = (root, selectors) => {
    if (!root) return [];
    const out = [];
    const seen = new Set();
    for (const match of queryAllUnique(root, selectors)) {
      for (const control of expandInteractive(match)) {
        if (isVisible(control) && !seen.has(control)) {
          seen.add(control);
          out.push(control);
        }
      }
    }
    return out;
  };

  const hasIcon = (root, ...names) => {
    if (!root) return false;
    for (const name of names) {
      if (root.querySelector(`mat-icon[fonticon="${name}"], mat-icon[data-mat-icon-name="${name}"], [fonticon="${name}"]`)) {
        return true;
      }
    }
    for (const span of root.querySelectorAll('span[aria-hidden="true"]')) {
      if (names.includes((span.textContent || '').trim())) return true;
    }
    return false;
  };

  const tagOf = el => (el && typeof el.tagName === 'string' ? el.tagName.toLowerCase() : null);

  const safeToken = v => {
    if (typeof v !== 'string') return null;
    const t = v.trim();
    return /^[A-Za-z0-9_.:-]{1,64}$/.test(t) ? t : null;
  };

  const getAriaControls = trigger => {
    if (!trigger) return null;
    const owners = [
      trigger,
      trigger.parentElement,
      typeof trigger.closest === 'function' ? trigger.closest('[data-test-id="actions-menu-button"]') : null,
    ];
    for (const el of owners) {
      const value = el?.getAttribute?.('aria-controls');
      if (value) return value;
    }
    return null;
  };

  const findSidebarScroller = spec => {
    const legacyList = document.querySelector('conversations-list[data-test-id="all-conversations"]');
    if (spec.scrollerMode === 'infinite-scroller' && legacyList) {
      return legacyList.closest('infinite-scroller') || legacyList.querySelector('infinite-scroller');
    }
    const container = queryFirst(document, spec.sidebarContainer, { normalize: false });
    if (!container) return null;
    const infinite = container.closest('infinite-scroller') || container.querySelector('infinite-scroller');
    if (infinite) return infinite;
    const firstRow = queryFirst(container, spec.conversationRows, { normalize: false });
    let node = firstRow ? firstRow.parentElement : container;
    while (node && node !== document.body) {
      if (/auto|scroll/.test(getComputedStyle(node).overflowY)) return node;
      node = node.parentElement;
    }
    return [...container.querySelectorAll('*')].find(el =>
      el.scrollHeight > el.clientHeight + 10 && /auto|scroll/.test(getComputedStyle(el).overflowY)
    ) || null;
  };

  const buildDiag = (variant, spec, phase, extra = {}) => {
    const rows = queryAllUnique(document, spec.conversationRows);
    const trigger = extra.trigger ?? null;
    const controlId = 'ariaControls' in extra ? extra.ariaControls : getAriaControls(trigger);
    const diag = {
      variant,
      phase,
      innerWidth: typeof window.innerWidth === 'number' ? window.innerWidth : null,
      rowTag: tagOf(extra.row),
      triggerTag: tagOf(trigger),
      triggerConnected: typeof trigger?.isConnected === 'boolean' ? trigger.isConnected : null,
      ariaControls: safeToken(controlId),
      visibleMenusCount: findVisible(document, spec.menuSelector).length,
      visibleDialogsCount: findVisible(document, spec.dialogSelector).length,
      rowCount: rows.length,
      visibleRowCount: rows.filter(isVisible).length,
      hasMobileRow: Boolean(
        document.querySelector('gem-nav-list-item.is-mobile, [data-test-id="conversation"].is-mobile')
      ),
    };
    for (const key of [
      'matchingRowCount',
      'deleteCandidateCount',
      'confirmCandidateCount',
      'triggerRetries',
    ]) {
      if (typeof extra[key] === 'number') diag[key] = extra[key];
    }
    for (const key of ['controlledFound', 'controlledVisible']) {
      if (typeof extra[key] === 'boolean') diag[key] = extra[key];
    }
    if (extra.dialog) diag.dialogTag = tagOf(extra.dialog);
    return diag;
  };

  const variant = detectVariant();
  const spec = VARIANTS[variant] || VARIANTS.unknown;

  // ---------------------------------------------------------------------------
  // 1. Origin, account, and target URL invariants
  // ---------------------------------------------------------------------------
  const expected = new URL(args.url);
  const here = new URL(location.href);
  if (here.pathname.startsWith('/sorry') || findVisible(document, COMMON.verification).length) {
    return { state: 'verification_required' };
  }
  if (here.href === 'about:blank' && !window.__volvoxcodeChatDeletion) {
    return {
      state: 'waiting',
      step: 'initial conversation navigation',
      diag: buildDiag(variant, spec, 'locate'),
    };
  }
  if (here.hostname === 'accounts.google.com') return { state: 'auth_required' };
  if (here.origin !== 'https://gemini.google.com' || expected.origin !== here.origin) {
    return {
      state: 'error',
      error: 'cleanup tab is not on the expected Gemini origin',
      diag: buildDiag(variant, spec, window.__volvoxcodeChatDeletion?.phase || 'locate'),
    };
  }

  const accountScope = u => {
    const match = u.pathname.match(/^(?:\/u\/(\d+))?\/app(?:\/[A-Za-z0-9_-]+)?\/?$/);
    if (!match) return null;
    const query = u.searchParams.get('authuser');
    if (match[1] && query !== null && match[1] !== query) return null;
    return query ?? match[1] ?? '0';
  };
  if (accountScope(here) === null || accountScope(here) !== accountScope(expected)) {
    return {
      state: 'error',
      error: 'cleanup tab switched Google accounts',
      diag: buildDiag(variant, spec, window.__volvoxcodeChatDeletion?.phase || 'locate'),
    };
  }

  const chatId = path => {
    const segs = path.split('/').filter(Boolean);
    if (segs.length === 2 && segs[0] === 'app') return segs[1];
    if (segs.length === 4 && segs[0] === 'u' && /^\d+$/.test(segs[1]) && segs[2] === 'app') return segs[3];
    return null;
  };
  const expectedId = chatId(expected.pathname);
  if (!expectedId) {
    return {
      state: 'error',
      error: 'cleanup requires an exact conversation URL',
      diag: buildDiag(variant, spec, window.__volvoxcodeChatDeletion?.phase || 'locate'),
    };
  }

  const linkMatches = el => {
    try {
      const u = new URL(el.getAttribute('href'), here);
      if (!u.searchParams.has('authuser') && here.searchParams.has('authuser')) {
        u.searchParams.set('authuser', here.searchParams.get('authuser'));
      }
      return u.origin === expected.origin && accountScope(u) === accountScope(expected) && chatId(u.pathname) === expectedId;
    } catch {
      return false;
    }
  };

  const matchingRows = activeSpec =>
    queryAllUnique(document, activeSpec.conversationRows)
      .filter(row => [...row.querySelectorAll('a[href]')].some(linkMatches));

  // ---------------------------------------------------------------------------
  // 2. Scoped state machine (locate -> open menu -> delete -> confirm -> verify)
  // ---------------------------------------------------------------------------
  let state = window.__volvoxcodeChatDeletion;
  if (state && state.url !== args.url && state.phase === 'done') {
    delete window.__volvoxcodeChatDeletion;
    delete window.__volvoxcodeChatRetry;
    state = null;
  }
  if (state && state.url !== args.url) {
    return {
      state: 'error',
      error: 'cleanup identity changed',
      diag: buildDiag(variant, spec, state.phase, { row: state.row, trigger: state.trigger }),
    };
  }

  const activeVariant = state?.variant && VARIANTS[state.variant] ? state.variant : variant;
  const activeSpec = VARIANTS[activeVariant] || spec;

  if (!state) {
    const searchDialog = findVisible(document, '[role="dialog"]')
      .find(dialog => dialog.querySelector('input[type="search"]'));
    if (searchDialog) {
      const link = findVisible(searchDialog, 'a[href]').find(linkMatches);
      if (link) {
        link.click();
        return {
          state: 'waiting',
          step: 'opening exact conversation from search',
          diag: buildDiag(variant, spec, 'locate'),
        };
      }
      const scroller = [...searchDialog.querySelectorAll('*')].find(
        el => el.scrollHeight > el.clientHeight + 10 && /auto|scroll/.test(getComputedStyle(el).overflowY)
      );
      if (scroller) scroller.scrollTop = scroller.scrollHeight;
      return {
        state: 'waiting',
        step: 'exact conversation in search results',
        diag: buildDiag(variant, spec, 'locate'),
      };
    }

    const allMatches = matchingRows(spec);
    const matches = allMatches.filter(isVisible);
    if (!matches.length) {
      const hasVisibleRows = queryAllUnique(document, spec.conversationRows).some(isVisible);
      const openBtn = queryFirst(document, COMMON.sideNavOpen);
      if (isVisible(openBtn) && openBtn.getAttribute('aria-expanded') !== 'true' && !hasVisibleRows) {
        openBtn.click();
        return {
          state: 'waiting',
          step: 'opening conversation sidebar',
          diag: buildDiag(variant, spec, 'locate', { matchingRowCount: allMatches.length }),
        };
      }
      const sparkleExpand = queryFirst(document, COMMON.sideNavSparkle);
      if (isVisible(sparkleExpand) && hasIcon(sparkleExpand, 'side_nav_expand') && !hasVisibleRows) {
        sparkleExpand.click();
        return {
          state: 'waiting',
          step: 'opening conversation sidebar',
          diag: buildDiag(variant, spec, 'locate', { matchingRowCount: allMatches.length }),
        };
      }
      if (!queryFirst(document, spec.sidebarContainer, { normalize: false })) {
        const search = queryFirst(document, COMMON.searchChatsButton);
        if (isVisible(search)) {
          search.click();
          return {
            state: 'waiting',
            step: 'opening conversation search',
            diag: buildDiag(variant, spec, 'locate', { matchingRowCount: allMatches.length }),
          };
        }
      }

      const scroller = findSidebarScroller(spec);
      let lookup = window.__volvoxcodeChatLookup;
      if (!lookup || lookup.url !== args.url) {
        lookup = window.__volvoxcodeChatLookup = {
          url: args.url,
          scrollAt: Date.now(),
          bottomSince: null,
        };
        if (scroller) {
          scroller.scrollTop = 0;
          scroller.dispatchEvent(new Event('scroll'));
        }
      }
      const atBottom = !scroller || scroller.scrollTop + scroller.clientHeight >= scroller.scrollHeight - 2;
      if (atBottom) lookup.bottomSince ??= Date.now();
      else lookup.bottomSince = null;
      if (scroller && Date.now() - lookup.scrollAt > 700) {
        lookup.scrollAt = Date.now();
        scroller.scrollTop += Math.max(100, scroller.clientHeight * 0.8);
        scroller.dispatchEvent(new Event('scroll'));
      }
      const diag = buildDiag(variant, spec, 'locate', { matchingRowCount: allMatches.length });
      if (document.readyState === 'complete' && lookup.bottomSince !== null && Date.now() - lookup.bottomSince >= 3000) {
        return { state: 'missing_on_page', diag };
      }
      return { state: 'waiting', step: 'exact conversation link in sidebar', diag };
    }

    const row = matches[0];
    const trigger = queryFirst(row, spec.rowActionsTrigger);
    if (!trigger) {
      return {
        state: 'error',
        error: 'conversation action control is unavailable',
        diag: buildDiag(variant, spec, 'locate', { row, matchingRowCount: allMatches.length }),
      };
    }
    state = window.__volvoxcodeChatDeletion = {
      url: args.url,
      pageUrl: here.href,
      variant,
      phase: 'menu',
      row,
      trigger,
      oldMenus: findVisible(document, spec.menuSelector),
    };
    trigger.click();
    return {
      state: 'waiting',
      step: 'conversation actions menu',
      diag: buildDiag(variant, spec, 'menu', { row, trigger, matchingRowCount: allMatches.length }),
    };
  }

  if (state.phase === 'menu') {
    const trigger = state.trigger;
    const controlId = getAriaControls(trigger);
    const controlled = controlId ? document.getElementById(controlId) : null;
    if (here.href !== state.pageUrl) {
      return {
        state: 'error',
        error: 'page changed before deletion',
        diag: buildDiag(activeVariant, activeSpec, 'menu', {
          row: state.row,
          trigger,
          ariaControls: controlId,
          controlledFound: Boolean(controlled),
          controlledVisible: isVisible(controlled),
        }),
      };
    }
    const controlledVisible = isVisible(controlled);
    const menus = controlledVisible
      ? [controlled]
      : findVisible(document, activeSpec.menuSelector).filter(menu => !state.oldMenus.includes(menu));
    if (!trigger?.isConnected && !controlledVisible) {
      // Hydration or row re-render can detach the button before any delete click runs.
      // Reacquire only this exact conversation's row up to a bounded retry count.
      let retry = window.__volvoxcodeChatRetry;
      if (!retry || retry.url !== args.url) {
        retry = window.__volvoxcodeChatRetry = { url: args.url, count: 0 };
      }
      retry.count += 1;
      const diag = buildDiag(activeVariant, activeSpec, 'menu', {
        row: state.row,
        trigger,
        ariaControls: controlId,
        controlledFound: Boolean(controlled),
        controlledVisible: false,
        triggerRetries: retry.count,
      });
      if (retry.count >= MAX_TRIGGER_RETRIES) {
        return {
          state: 'error',
          error: 'conversation actions trigger detached repeatedly',
          diag,
        };
      }
      delete window.__volvoxcodeChatDeletion;
      return {
        state: 'waiting',
        step: 'conversation actions button replaced',
        diag,
      };
    }
    if (menus.length !== 1) {
      return {
        state: 'waiting',
        step: 'scoped conversation actions menu',
        diag: buildDiag(activeVariant, activeSpec, 'menu', {
          row: state.row,
          trigger,
          ariaControls: controlId,
          controlledFound: Boolean(controlled),
          controlledVisible,
        }),
      };
    }
    const buttons = findVisibleInteractive(menus[0], activeSpec.deleteAction);
    if (buttons.length !== 1) {
      return {
        state: 'error',
        error: 'delete action is unavailable for this conversation',
        diag: buildDiag(activeVariant, activeSpec, 'menu', {
          row: state.row,
          trigger,
          ariaControls: controlId,
          controlledFound: Boolean(controlled),
          controlledVisible,
          deleteCandidateCount: buttons.length,
        }),
      };
    }
    state.oldDialogs = findVisible(document, activeSpec.dialogSelector);
    state.phase = 'confirm';
    buttons[0].click();
    return {
      state: 'waiting',
      step: 'delete confirmation or removal',
      diag: buildDiag(activeVariant, activeSpec, 'confirm', {
        row: state.row,
        trigger,
        ariaControls: controlId,
        controlledFound: Boolean(controlled),
        controlledVisible,
      }),
    };
  }

  const dialogs = findVisible(document, activeSpec.dialogSelector)
    .filter(dialog => !state.oldDialogs.includes(dialog));
  if (state.phase === 'confirm' && dialogs.length) {
    if (dialogs.length !== 1 || here.href !== state.pageUrl) {
      return {
        state: 'error',
        error: 'ambiguous conversation deletion dialog',
        diag: buildDiag(activeVariant, activeSpec, 'confirm', {
          row: state.row,
          trigger: state.trigger,
          dialog: dialogs[0],
        }),
      };
    }
    const buttons = findVisibleInteractive(dialogs[0], activeSpec.confirmAction);
    if (buttons.length !== 1) {
      return {
        state: 'error',
        error: 'delete confirmation control is unavailable',
        diag: buildDiag(activeVariant, activeSpec, 'confirm', {
          row: state.row,
          trigger: state.trigger,
          dialog: dialogs[0],
          confirmCandidateCount: buttons.length,
        }),
      };
    }
    state.phase = 'verify';
    buttons[0].click();
    return {
      state: 'waiting',
      step: 'waiting for confirmed removal',
      diag: buildDiag(activeVariant, activeSpec, 'verify', {
        row: state.row,
        trigger: state.trigger,
      }),
    };
  }

  const remaining = matchingRows(activeSpec);
  if (!remaining.length && !dialogs.length) {
    state.absentSince ??= Date.now();
    if (Date.now() - state.absentSince >= 1500) {
      state.phase = 'done';
      delete window.__volvoxcodeChatRetry;
      return { state: 'deleted' };
    }
  } else {
    state.absentSince = null;
  }
  return {
    state: 'waiting',
    step: 'conversation removal acknowledgement',
    diag: buildDiag(activeVariant, activeSpec, state.phase, {
      row: state.row,
      trigger: state.trigger,
      matchingRowCount: remaining.length,
      dialog: dialogs[0],
    }),
  };
})
