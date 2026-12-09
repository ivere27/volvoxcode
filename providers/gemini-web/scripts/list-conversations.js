// Read-only sidebar pagination observer.
// Completion is established from the observed network cursor in Rust, never from
// a stable number of DOM rows.
(args => {
  const SELECTORS = {
    verification: 'iframe[src*="recaptcha"][src*="bframe"], iframe[src*="challenge"], #captcha, form[action*="/sorry"]',
    legacyList: 'conversations-list[data-test-id="all-conversations"]',
    islandSideNav: '[data-test-id="side-nav"]',
    conversationLinks: [
      'conversations-list [data-test-id="conversation"] a[href]',
      '[data-test-id="side-nav"] [data-test-id="conversation"] a[href]',
    ].join(', '),
    sideNavOpen: '[data-test-id="side-nav-open-button"]',
    sideNavSparkle: '[data-test-id="side-nav-sparkle-button"]',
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

  const findScroller = container => {
    if (!container) return null;
    const legacy = container.closest('infinite-scroller') || container.querySelector('infinite-scroller');
    if (legacy) return legacy;
    const firstRow = container.querySelector('[data-test-id="conversation"]');
    let node = firstRow ? firstRow.parentElement : container;
    while (node && node !== document.body) {
      if (/auto|scroll/.test(getComputedStyle(node).overflowY)) return node;
      node = node.parentElement;
    }
    return [...container.querySelectorAll('*')].find(el =>
      el.scrollHeight > el.clientHeight + 10 && /auto|scroll/.test(getComputedStyle(el).overflowY)
    ) || null;
  };

  const here = new URL(location.href);
  if (
    (/(^|\.)google\.com$/.test(here.hostname) && /^\/sorry(?:\/|$)/.test(here.pathname)) ||
    [...document.querySelectorAll(SELECTORS.verification)].some(isVisible)
  ) {
    return { state: 'verification_required' };
  }
  if (here.hostname === 'accounts.google.com') return { state: 'auth_required' };
  if (here.origin !== 'https://gemini.google.com') return { state: 'waiting' };

  const container =
    document.querySelector(SELECTORS.legacyList) ||
    document.querySelector(SELECTORS.islandSideNav);

  const hasVisibleLinks = [...document.querySelectorAll(SELECTORS.conversationLinks)].some(isVisible);
  let openingSidebar = false;
  const openBtn = document.querySelector(SELECTORS.sideNavOpen);
  const sparkleExpand = document.querySelector(SELECTORS.sideNavSparkle);
  if (
    isVisible(openBtn) &&
    openBtn.getAttribute('aria-expanded') !== 'true' &&
    (!container || !isVisible(container) || !hasVisibleLinks)
  ) {
    openBtn.click();
    openingSidebar = true;
  } else if (
    (!container || !isVisible(container) || !hasVisibleLinks) &&
    isVisible(sparkleExpand) &&
    hasIcon(sparkleExpand, 'side_nav_expand')
  ) {
    sparkleExpand.click();
    openingSidebar = true;
  }

  const seen = new Set();
  const urls = [];
  for (const a of document.querySelectorAll(SELECTORS.conversationLinks)) {
    const u = new URL(a.getAttribute('href'), location.href);
    if (u.origin === here.origin && /^\/(?:u\/\d+\/)?app\/[A-Za-z0-9_-]+$/.test(u.pathname)) {
      if (!u.searchParams.has('authuser') && here.searchParams.has('authuser')) {
        u.searchParams.set('authuser', here.searchParams.get('authuser'));
      }
      u.hash = '';
      if (!seen.has(u.href)) {
        seen.add(u.href);
        urls.push(u.href);
      }
    }
  }

  if (args.scroll && container) {
    const scroller = findScroller(container);
    if (scroller) {
      scroller.scrollTop = scroller.scrollHeight;
      scroller.dispatchEvent(new Event('scroll'));
    }
  }

  return { state: container && !openingSidebar ? 'ready' : 'waiting', url: location.href, urls };
})
