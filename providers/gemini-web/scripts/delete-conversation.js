// Scoped conversation deletion adapter.
// Destructive controls are strictly scoped to an exact recorded conversation link.
// The cleanup worker reuses one maintenance page for successive deletions.
(args => {
  const SELECTORS = {
    verification: 'iframe[src*="recaptcha"][src*="bframe"], iframe[src*="challenge"], #captcha, form[action*="/sorry"]',
    sidebarContainer: 'conversations-list[data-test-id="all-conversations"], [data-test-id="side-nav"]',
    conversationRows: [
      'conversations-list [data-test-id="conversation"]',
      '[data-test-id="all-conversations"] [data-test-id="conversation"]',
      '[data-test-id="side-nav"] [data-test-id="conversation"]',
    ].join(', '),
    rowActionsTrigger: [
      '[data-test-id="actions-menu-button"] button',
      '[data-test-id="actions-menu-button"]',
      '[data-test-id="conversation-menu-button"]',
      '.conversation-menu-button',
    ].join(', '),
    searchChatsButton: '[data-test-id="search-chats-button"] button, button[aria-label="Search chats"]',
    sideNavOpen: '[data-test-id="side-nav-open-button"]',
    sideNavSparkle: '[data-test-id="side-nav-sparkle-button"]',
    deleteAction: '[data-test-id="delete-button"], [data-test-id="delete-conversation-button"]',
    confirmAction: [
      '[data-test-id="confirm-button"]',
      '[data-test-id="confirm-delete-button"]',
      '[data-test-id="delete-button"]',
      '.confirm-button',
      '.delete-button',
      'message-dialog gem-button[cdkfocusinitial] button[jslog^="186009;"]',
    ].join(', '),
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

  const findVisible = (root, selector) => [...root.querySelectorAll(selector)].filter(isVisible);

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

  const findSidebarScroller = () => {
    const legacyList = document.querySelector('conversations-list[data-test-id="all-conversations"]');
    if (legacyList) {
      return legacyList.closest('infinite-scroller') || legacyList.querySelector('infinite-scroller');
    }
    const sideNav = document.querySelector('[data-test-id="side-nav"]');
    if (!sideNav) return null;
    const firstRow = sideNav.querySelector('[data-test-id="conversation"]');
    let node = firstRow ? firstRow.parentElement : sideNav;
    while (node && node !== document.body) {
      if (/auto|scroll/.test(getComputedStyle(node).overflowY)) return node;
      node = node.parentElement;
    }
    return [...sideNav.querySelectorAll('*')].find(el =>
      el.scrollHeight > el.clientHeight + 10 && /auto|scroll/.test(getComputedStyle(el).overflowY)
    ) || null;
  };

  // ---------------------------------------------------------------------------
  // 1. Origin, account, and target URL invariants
  // ---------------------------------------------------------------------------
  const expected = new URL(args.url);
  const here = new URL(location.href);
  if (here.pathname.startsWith('/sorry') || findVisible(document, SELECTORS.verification).length) {
    return { state: 'verification_required' };
  }
  if (here.href === 'about:blank' && !window.__volvoxcodeChatDeletion) {
    return { state: 'waiting', step: 'initial conversation navigation' };
  }
  if (here.hostname === 'accounts.google.com') return { state: 'auth_required' };
  if (here.origin !== 'https://gemini.google.com' || expected.origin !== here.origin) {
    return { state: 'error', error: 'cleanup tab is not on the expected Gemini origin' };
  }

  const accountScope = u => {
    const match = u.pathname.match(/^(?:\/u\/(\d+))?\/app(?:\/[A-Za-z0-9_-]+)?\/?$/);
    if (!match) return null;
    const query = u.searchParams.get('authuser');
    if (match[1] && query !== null && match[1] !== query) return null;
    return query ?? match[1] ?? '0';
  };
  if (accountScope(here) === null || accountScope(here) !== accountScope(expected)) {
    return { state: 'error', error: 'cleanup tab switched Google accounts' };
  }

  const chatId = path => {
    const segs = path.split('/').filter(Boolean);
    if (segs.length === 2 && segs[0] === 'app') return segs[1];
    if (segs.length === 4 && segs[0] === 'u' && /^\d+$/.test(segs[1]) && segs[2] === 'app') return segs[3];
    return null;
  };
  const expectedId = chatId(expected.pathname);
  if (!expectedId) return { state: 'error', error: 'cleanup requires an exact conversation URL' };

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

  const matchingRows = () =>
    [...document.querySelectorAll(SELECTORS.conversationRows)]
      .filter(row => [...row.querySelectorAll('a[href]')].some(linkMatches));

  // ---------------------------------------------------------------------------
  // 2. Scoped state machine (locate -> open menu -> delete -> confirm -> verify)
  // ---------------------------------------------------------------------------
  let state = window.__volvoxcodeChatDeletion;
  if (state && state.url !== args.url && state.phase === 'done') {
    delete window.__volvoxcodeChatDeletion;
    state = null;
  }
  if (state && state.url !== args.url) {
    return { state: 'error', error: 'cleanup identity changed' };
  }

  if (!state) {
    const searchDialog = findVisible(document, '[role="dialog"]')
      .find(dialog => dialog.querySelector('input[type="search"]'));
    if (searchDialog) {
      const link = findVisible(searchDialog, 'a[href]').find(linkMatches);
      if (link) {
        link.click();
        return { state: 'waiting', step: 'opening exact conversation from search' };
      }
      const scroller = [...searchDialog.querySelectorAll('*')].find(
        el => el.scrollHeight > el.clientHeight + 10 && /auto|scroll/.test(getComputedStyle(el).overflowY)
      );
      if (scroller) scroller.scrollTop = scroller.scrollHeight;
      return { state: 'waiting', step: 'exact conversation in search results' };
    }

    const matches = matchingRows().filter(isVisible);
    if (!matches.length) {
      const hasVisibleRows = [...document.querySelectorAll(SELECTORS.conversationRows)].some(isVisible);
      const openBtn = document.querySelector(SELECTORS.sideNavOpen);
      if (isVisible(openBtn) && openBtn.getAttribute('aria-expanded') !== 'true' && !hasVisibleRows) {
        openBtn.click();
        return { state: 'waiting', step: 'opening conversation sidebar' };
      }
      const sparkleExpand = document.querySelector(SELECTORS.sideNavSparkle);
      if (isVisible(sparkleExpand) && hasIcon(sparkleExpand, 'side_nav_expand') && !hasVisibleRows) {
        sparkleExpand.click();
        return { state: 'waiting', step: 'opening conversation sidebar' };
      }
      if (!document.querySelector(SELECTORS.sidebarContainer)) {
        const search = document.querySelector(SELECTORS.searchChatsButton);
        if (isVisible(search)) {
          search.click();
          return { state: 'waiting', step: 'opening conversation search' };
        }
      }

      const scroller = findSidebarScroller();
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
      if (document.readyState === 'complete' && lookup.bottomSince !== null && Date.now() - lookup.bottomSince >= 3000) {
        return { state: 'missing_on_page' };
      }
      return { state: 'waiting', step: 'exact conversation link in sidebar' };
    }

    const row = matches[0];
    const trigger = row.querySelector(SELECTORS.rowActionsTrigger);
    if (!trigger) return { state: 'error', error: 'conversation action control is unavailable' };
    state = window.__volvoxcodeChatDeletion = {
      url: args.url,
      pageUrl: here.href,
      phase: 'menu',
      trigger,
      oldMenus: findVisible(document, '[role="menu"]'),
    };
    trigger.click();
    return { state: 'waiting', step: 'conversation actions menu' };
  }

  if (state.phase === 'menu') {
    if (here.href !== state.pageUrl) return { state: 'error', error: 'page changed before deletion' };
    const trigger = state.trigger;
    const controlId = [trigger, trigger.parentElement].map(e => e?.getAttribute('aria-controls')).find(Boolean);
    const controlled = controlId ? document.getElementById(controlId) : null;
    const menus = isVisible(controlled)
      ? [controlled]
      : findVisible(document, '[role="menu"]').filter(menu => !state.oldMenus.includes(menu));
    if (menus.length !== 1) return { state: 'waiting', step: 'scoped conversation actions menu' };
    const buttons = findVisible(menus[0], SELECTORS.deleteAction);
    if (buttons.length !== 1) return { state: 'error', error: 'delete action is unavailable for this conversation' };
    state.oldDialogs = findVisible(document, '[role="dialog"], [role="alertdialog"]');
    state.phase = 'confirm';
    buttons[0].click();
    return { state: 'waiting', step: 'delete confirmation or removal' };
  }

  const dialogs = findVisible(document, '[role="dialog"], [role="alertdialog"]')
    .filter(dialog => !state.oldDialogs.includes(dialog));
  if (state.phase === 'confirm' && dialogs.length) {
    if (dialogs.length !== 1 || here.href !== state.pageUrl) {
      return { state: 'error', error: 'ambiguous conversation deletion dialog' };
    }
    const buttons = findVisible(dialogs[0], SELECTORS.confirmAction);
    if (buttons.length !== 1) return { state: 'error', error: 'delete confirmation control is unavailable' };
    state.phase = 'verify';
    buttons[0].click();
    return { state: 'waiting', step: 'waiting for confirmed removal' };
  }

  if (!matchingRows().length && !dialogs.length) {
    state.absentSince ??= Date.now();
    if (Date.now() - state.absentSince >= 1500) {
      state.phase = 'done';
      return { state: 'deleted' };
    }
  } else {
    state.absentSince = null;
  }
  return { state: 'waiting', step: 'conversation removal acknowledgement' };
})
