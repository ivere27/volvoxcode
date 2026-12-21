// Gemini Web UI driver.
//
// Design principles:
// - Read-only by default: never mutate page HTML structure or styles.
// - Contract-first locators: prefer explicit test IDs and WAI-ARIA relationships
//   (aria-controls, role, aria-checked, aria-pressed) over framework CSS classes.
// - Locale-independent: never rely on translated button text for control decisions.
// - Supports both the current Island UI (React / Base UI / Lexical) and legacy
//   Angular Material / Quill pages served during rollout.
(args => {
  // ---------------------------------------------------------------------------
  // 1. Declarative DOM contract selectors
  // ---------------------------------------------------------------------------
  const SELECTORS = {
    editor: [
      '[data-test-id="prompt-input"][contenteditable="true"]',
      '[data-lexical-editor="true"][contenteditable="true"]',
      'rich-textarea [contenteditable="true"]',
      '.ql-editor[contenteditable="true"]',
    ],

    send: ['[data-test-id="send-button"]', 'button.send-button'],
    stop: '[data-test-id="stop-button"]',

    tempButton: [
      '[data-test-id="temp-chat-button"]',
      '[data-test-id="temporary-chat-button"]',
      '[data-test-id="temp-chat-button-container"] button',
      'temp-chat-button button',
    ],

    tempActiveIndicator: [
      '[data-test-id="temporary-chat-zero-state"]',
      '[data-test-id="temporary-chat-header"]',
      '[data-test-id="temp-chat-badge"]',
      'chat-window.is-temporary-chat',
      '.is-temporary-chat',
      '.temporary-chat-card',
      '.temporary-chat-card-container',
      '.temp-chat-banner',
      '.temporary-chat-indicator',
      'temp-chat-button .temp-chat-on',
    ].join(', '),

    newChatNested: '[data-test-id="new-chat-button"] a, [data-test-id="new-chat-button"] button',
    newChatDirect: [
      '[data-test-id="new-chat-button"]',
      'a[href="/app"][mat-list-item]',
      'a[href^="/u/"][href$="/app"][mat-list-item]',
    ],
    sideNavOpen: '[data-test-id="side-nav-open-button"]',
    sideNavSparkle: '[data-test-id="side-nav-sparkle-button"]',

    modelsButton: ['[data-test-id="bard-mode-menu-button"]', 'button.input-area-switch'],
    legacyModelLabel: '[data-test-id="logo-pill-label-container"]',
    legacyModelMenu: 'gem-menu[data-test-id="gem-mode-menu"]',
    legacyTitle: '.label,.mode-title',
    legacyDesc: '.sublabel,.mode-desc',
    thinkingValue: 'thinking_level',
    modeOptionPrefix: 'bard-mode-option-',

    uploadButton: '[data-test-id="upload-button"]',
    legacyChip: [
      'uploader-file-preview',
      'uploader-image-preview',
      '[data-test-id="file-preview"]',
      '[data-test-id="image-preview"]',
      '.file-preview',
      '.image-preview',
      '.gem-attachment',
    ].join(', '),
    chipName: ['[data-test-id="file-name"]', '.file-name', '.filename'],
    chipPending: 'mat-progress-spinner, mat-spinner, [role="progressbar"], [aria-busy="true"], .loading',
    chipError: '.gem-attachment-loading-error',

    responses: 'model-response, [data-test-id="model-response"]',
    generatedImages: [
      '[data-testid="image-media-container"] img',
      '[data-stream-block*="ImageGenerationOutput"] img',
      'generated-image img',
      'generated-images img',
      '.generated-image img',
      'img.image',
    ].join(', '),

    authSignedIn: '[data-test-id="profile-avatar"], a[href*="SignOutOptions"]',
    authSignedOut: [
      'a[href*="accounts.google.com/ServiceLogin"]',
      'a[aria-label*="Sign in" i]',
      'button[aria-label*="Sign in" i]',
    ].join(', '),
    verification: [
      'iframe[src*="recaptcha"][src*="bframe"]',
      'iframe[src*="challenge"]',
      '#captcha',
      'form[action*="/sorry"]',
    ].join(', '),

    overlayBackdrop: '.cdk-overlay-backdrop, [role="menu"][data-open]',
  };

  // ---------------------------------------------------------------------------
  // 2. Pure DOM & geometry helpers
  // ---------------------------------------------------------------------------
  const isVisible = el => {
    if (!el || !el.isConnected || el.getClientRects().length === 0) return false;
    // Base UI keeps dismissed popups mounted with [data-closed] and opacity: 0.
    if (el.closest('[data-closed], [hidden]')) return false;
    const style = getComputedStyle(el);
    if (style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') {
      return false;
    }
    return typeof el.checkVisibility === 'function'
      ? el.checkVisibility({ checkOpacity: true, checkVisibilityCSS: true })
      : true;
  };

  const pickByPriority = (selector, candidates) => {
    if (candidates.length <= 1) return candidates[0] || null;
    for (const item of selector) {
      const match = candidates.find(el => el.matches(item));
      if (match) return match;
    }
    return candidates[0] || null;
  };

  const queryFirst = (selector, root = document) => {
    if (!Array.isArray(selector)) return root.querySelector(selector);
    return pickByPriority(selector, [...root.querySelectorAll(selector.join(', '))]);
  };

  const queryVisible = (selector, root = document) => {
    if (!Array.isArray(selector)) {
      return [...root.querySelectorAll(selector)].find(isVisible) || null;
    }
    return pickByPriority(
      selector,
      [...root.querySelectorAll(selector.join(', '))].filter(isVisible)
    );
  };

  const isEnabled = el =>
    !!el && !el.disabled && el.getAttribute('aria-disabled') !== 'true';

  const deepQueryAll = (selector, root = document) => {
    const results = [...root.querySelectorAll(selector)];
    for (const el of root.querySelectorAll('*')) {
      if (el.shadowRoot) results.push(...deepQueryAll(selector, el.shadowRoot));
    }
    return results;
  };

  // Matches both legacy <mat-icon fonticon="..."> and Island Material Symbols
  // ligature spans (<span aria-hidden="true">icon_name</span>).
  const hasIcon = (root, ...names) => {
    if (!root) return false;
    for (const name of names) {
      if (root.querySelector(`mat-icon[fonticon="${name}"], mat-icon[data-mat-icon-name="${name}"]`)) {
        return true;
      }
    }
    for (const span of root.querySelectorAll('span[aria-hidden="true"]')) {
      const ligature = (span.textContent || '').trim();
      if (names.includes(ligature)) return true;
    }
    return false;
  };

  const queryVisibleButtonWithIcon = (names, root = document) =>
    [...root.querySelectorAll('button')].find(btn => isVisible(btn) && hasIcon(btn, ...names)) || null;

  // Reads human-visible text while skipping decorative/icon ligature nodes.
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

  // Extracts separate visible text fragments (e.g. Base UI menu title + subtitle).
  const visibleTextLines = el => {
    if (!el) return [];
    const lines = [];
    const walk = node => {
      if (node.nodeType === Node.TEXT_NODE) {
        const text = (node.nodeValue || '').replace(/\s+/g, ' ').trim();
        if (text) lines.push(text);
        return;
      }
      if (node.nodeType !== Node.ELEMENT_NODE) return;
      if (node.tagName === 'MAT-ICON' || node.getAttribute('aria-hidden') === 'true' || node.hidden) {
        return;
      }
      for (const child of node.childNodes) walk(child);
    };
    walk(el);
    return lines;
  };

  const rectOf = (el, extra = {}) => {
    if (!el) return { ok: false };
    let r = el.getBoundingClientRect();
    const outOfView = r.top < 0 || r.left < 0 || r.bottom > window.innerHeight || r.right > window.innerWidth;
    if (outOfView) {
      el.scrollIntoView({ block: 'nearest', inline: 'nearest' });
      r = el.getBoundingClientRect();
    }
    if (!r || r.width < 2 || r.height < 2) return { ok: false, no_box: true, ...extra };
    const hit = document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2);
    if (hit && hit !== el && !el.contains(hit) && !hit.contains(el)) {
      return { ok: false, occluded: true, ...extra };
    }
    return { ok: true, x: r.left, y: r.top, width: r.width, height: r.height, ...extra };
  };

  // ---------------------------------------------------------------------------
  // 3. Domain element resolvers
  // ---------------------------------------------------------------------------
  const findEditor = () => queryVisible(SELECTORS.editor);
  const findComposerForm = () => findEditor()?.closest('form') || null;

  // Both Lexical and Quill represent each inserted line as a <p> element;
  // innerText inserts extra blank lines between paragraphs.
  const paragraphText = p => {
    if (!p.querySelector('br')) return p.textContent || '';
    let out = '';
    const walk = node => {
      if (node.nodeType === Node.TEXT_NODE) {
        out += node.nodeValue || '';
        return;
      }
      if (node.nodeName === 'BR') {
        if (node !== p.lastChild && !node.classList?.contains('ProseMirror-trailingBreak')) {
          out += '\n';
        }
        return;
      }
      for (const child of node.childNodes) walk(child);
    };
    walk(p);
    return out;
  };

  const readEditorText = (el = findEditor()) => {
    if (!el) return '';
    const children = [...el.children];
    if (children.length && children.every(child => child.tagName === 'P')) {
      return children.map(paragraphText).join('\n');
    }
    return el.innerText || '';
  };

  const findStopButton = () =>
    queryVisible(SELECTORS.stop) || queryVisibleButtonWithIcon(['stop']);

  const findSendButton = () => {
    const direct = queryVisible(SELECTORS.send);
    if (direct) return direct;
    const form = findComposerForm();
    if (form) {
      const submit = queryVisible('button[type="submit"]', form);
      if (submit) return submit;
    }
    return queryVisibleButtonWithIcon(['arrow_upward']);
  };

  const findTempButton = () => queryVisible(SELECTORS.tempButton);

  const isTemporaryChat = () => {
    if (queryVisible(SELECTORS.tempActiveIndicator)) return true;
    const btn = findTempButton();
    if (!btn) return false;
    return (
      btn.classList.contains('selected') ||
      btn.classList.contains('active') ||
      btn.getAttribute('aria-pressed') === 'true' ||
      btn.getAttribute('aria-selected') === 'true' ||
      hasIcon(btn, 'close')
    );
  };

  const findNewChatButton = () =>
    queryVisible(SELECTORS.newChatNested) || queryVisible(SELECTORS.newChatDirect);

  const findSideNavExpandButton = () => {
    const direct = queryVisible(SELECTORS.sideNavOpen);
    if (direct) return direct;
    const sparkle = queryVisible(SELECTORS.sideNavSparkle);
    return sparkle && hasIcon(sparkle, 'side_nav_expand') ? sparkle : null;
  };

  const findModelsButton = () => queryVisible(SELECTORS.modelsButton);

  const findUploadButton = () => {
    const direct = queryVisible(SELECTORS.uploadButton);
    if (direct) return direct;
    const form = findComposerForm();
    if (form) {
      const iconBtn = queryVisibleButtonWithIcon(['plus', 'add_2', 'add'], form);
      if (iconBtn) return iconBtn;
      const menuTrigger = [...form.querySelectorAll('button[aria-haspopup="menu"]')]
        .find(btn => isVisible(btn) && btn.getAttribute('data-test-id') !== 'bard-mode-menu-button');
      if (menuTrigger) return menuTrigger;
    }
    return queryVisibleButtonWithIcon(['plus', 'add_2', 'add']);
  };

  const findFileInputs = () =>
    deepQueryAll('input[type="file"]')
      .filter(el => !el.webkitdirectory && !el.hasAttribute('webkitdirectory'));

  // ---------------------------------------------------------------------------
  // 4. Auth & verification state
  // ---------------------------------------------------------------------------
  const isVerificationRequired = () =>
    location.pathname.startsWith('/sorry') || !!queryVisible(SELECTORS.verification);

  const isSignedIn = () => !!document.querySelector(SELECTORS.authSignedIn);

  const isSignedOut = () =>
    !isVerificationRequired() && !isSignedIn() && !!queryVisible(SELECTORS.authSignedOut);

  const EMAIL_RE = /[A-Z0-9._%+-]+@[A-Z0-9.-]+\.[A-Z]{2,}/i;
  const extractEmail = text => {
    if (typeof text !== 'string') return null;
    const match = text.match(EMAIL_RE);
    return match ? match[0].toLowerCase() : null;
  };

  const readAccountIdentity = () => {
    try {
      const fromWiz = extractEmail(window.WIZ_global_data && window.WIZ_global_data.oPEP7c);
      if (fromWiz) return fromWiz;
    } catch (_) {}
    const selectors = [
      'a[href*="SignOutOptions"]',
      '[data-test-id="profile-avatar"]',
      '[data-test-id="profile-avatar"] button',
      'a[aria-label*="@"]',
      'button[aria-label*="@"]',
      '[aria-label*="Google Account"]',
    ];
    for (const selector of selectors) {
      for (const el of document.querySelectorAll(selector)) {
        for (const attr of ['aria-label', 'title', 'data-email']) {
          const email = extractEmail(el.getAttribute(attr));
          if (email) return email;
        }
      }
    }
    return null;
  };

  const readAccountSlot = () => {
    const match = location.pathname.match(/^\/u\/(\d+)(?:\/|$)/);
    if (match) return match[1];
    try {
      const q = new URLSearchParams(location.search).get('authuser');
      if (q && /^\d+$/.test(q)) return q;
    } catch (_) {}
    return '0';
  };

  // ---------------------------------------------------------------------------
  // 5. Model & thinking menus (WAI-ARIA Base UI + legacy <gem-menu>)
  // ---------------------------------------------------------------------------
  const resolveControlledMenu = trigger => {
    if (!trigger) return null;
    const controlsId = trigger.getAttribute('aria-controls');
    if (!controlsId) return null;
    const target = document.getElementById(controlsId);
    if (!target) return null;
    if (target.matches('gem-menu, [role="menu"]')) {
      return isVisible(target) ? target : null;
    }
    const nested = queryVisible('gem-menu, [role="menu"]', target);
    return nested || (isVisible(target) ? target : null);
  };

  const findModelMenu = () => {
    const btn = findModelsButton();
    const controlled = resolveControlledMenu(btn);
    if (controlled) return controlled;

    const legacy = queryVisible(SELECTORS.legacyModelMenu);
    if (legacy) return legacy;

    if (btn?.id) {
      const labelled = [...document.querySelectorAll('[role="menu"]')]
        .find(menu => isVisible(menu) && menu.getAttribute('aria-labelledby') === btn.id);
      if (labelled) return labelled;
    }

    return [...document.querySelectorAll('[role="menu"]')]
      .find(menu => isVisible(menu) && !!menu.querySelector(`[data-test-id^="${SELECTORS.modeOptionPrefix}"]`)) || null;
  };

  const findDirectMenuItems = menu => {
    if (!menu) return [];
    const legacyItems = [...menu.querySelectorAll('gem-menu-item')].filter(el => {
      if (!isVisible(el)) return false;
      let parent = el.parentElement;
      while (parent && parent !== menu) {
        if (parent.matches('gem-menu, gem-menu-item')) return false;
        parent = parent.parentElement;
      }
      return parent === menu;
    });
    if (legacyItems.length) return legacyItems;

    return [...menu.querySelectorAll('[role="menuitemradio"], [role="menuitem"]')].filter(el => {
      if (!isVisible(el)) return false;
      let parent = el.parentElement;
      while (parent && parent !== menu) {
        if (parent.matches('[role="menu"], [role="menuitemradio"], [role="menuitem"]')) return false;
        parent = parent.parentElement;
      }
      return parent === menu;
    });
  };

  const isThinkingTrigger = el =>
    !!el && (
      el.getAttribute('value') === SELECTORS.thinkingValue ||
      (el.getAttribute('role') === 'menuitem' && el.getAttribute('aria-haspopup') === 'menu')
    );

  const findThinkingTrigger = () =>
    findDirectMenuItems(findModelMenu()).find(isThinkingTrigger) || null;

  const findThinkingMenu = () => {
    const root = findModelMenu();
    const trigger = findDirectMenuItems(root).find(isThinkingTrigger);
    if (!trigger) return null;

    const controlled = resolveControlledMenu(trigger);
    if (controlled) return controlled;

    if (trigger.id) {
      const labelled = [...document.querySelectorAll('[role="menu"]')]
        .find(menu => menu !== root && isVisible(menu) && menu.getAttribute('aria-labelledby') === trigger.id);
      if (labelled) return labelled;
    }

    const inline = trigger.querySelector('.expand-content');
    if (inline && !inline.hidden && !inline.closest('[data-closed], [hidden]')) return inline;

    const overlay = [...document.querySelectorAll('.cdk-overlay-container gem-menu, .cdk-overlay-container [role="menu"]')]
      .filter(isVisible)
      .find(el => el !== root && !root?.contains(el));
    return overlay || trigger;
  };

  const menuItemId = (el, index) => {
    const dataModeId = el.getAttribute('data-mode-id');
    if (dataModeId) return dataModeId;
    const testId = el.getAttribute('data-test-id') || '';
    if (testId.startsWith(SELECTORS.modeOptionPrefix)) {
      return testId.slice(SELECTORS.modeOptionPrefix.length);
    }
    return el.getAttribute('value') || `option:${index}`;
  };

  const parseMenuItem = (el, index, thinking = false) => {
    const titleEl = el.querySelector(SELECTORS.legacyTitle);
    const descEl = el.querySelector(SELECTORS.legacyDesc);
    let title = '';
    let desc = '';
    if (titleEl || descEl) {
      title = visibleText(titleEl);
      desc = visibleText(descEl);
    } else if (el.tagName !== 'GEM-MENU-ITEM') {
      const lines = visibleTextLines(el);
      const filtered =
        lines.length > 2 ? lines.filter(l => !/^(?:new|beta)$/i.test(l)) : lines;
      title = filtered[0] || '';
      desc = filtered[1] || '';
    } else {
      title = visibleTextLines(el)[0] || (el.innerText.split('\n')[0] || '').trim();
    }

    // When the description holds a model name (e.g. "4 Neon", or "Helium" under
    // a multi-word tagline like "Everyday help"), expose the model name as the
    // primary label.
    const titleWords = title ? title.split(/\s+/).length : 0;
    const descWords = desc ? desc.split(/\s+/).length : 0;
    const swap =
      !thinking &&
      !/\d/.test(title) &&
      desc.length > 0 &&
      desc.length <= 32 &&
      ((/\b\d+(?:\.\d+)?\b/.test(desc) && descWords <= 4) ||
        (titleWords >= 2 && descWords === 1));

    const ariaChecked = el.getAttribute('aria-checked');
    const selected =
      ariaChecked !== null
        ? ariaChecked === 'true'
        : (el.classList.contains('selected') || hasIcon(el, 'check', 'check_small'));

    return {
      index: index + 1,
      mode_id: menuItemId(el, index),
      label: swap ? desc : title,
      sublabel: swap ? title : desc,
      selected,
      locked: !isEnabled(el) || hasIcon(el, 'lock', 'hourglass_empty'),
      rate_limit_reset: el.querySelector('.rate-limit-info, .limit-reset')?.textContent?.trim() || null,
    };
  };

  const listMenuOptions = thinking => {
    const menu = thinking ? findThinkingMenu() : findModelMenu();
    if (!menu) return [];
    const items = findDirectMenuItems(menu);
    const filtered = thinking ? items : items.filter(el => !isThinkingTrigger(el));
    return filtered.map((el, index) => parseMenuItem(el, index, thinking));
  };

  const findMenuOptionElement = (id, thinking) => {
    const menu = thinking ? findThinkingMenu() : findModelMenu();
    if (!menu) return null;
    const items = findDirectMenuItems(menu);
    const filtered = thinking ? items : items.filter(el => !isThinkingTrigger(el));
    return filtered.find((el, index) => menuItemId(el, index) === id) || null;
  };

  // ---------------------------------------------------------------------------
  // 6. Attachment chips (Island composer <ul><li> + legacy preview tags)
  // ---------------------------------------------------------------------------
  const extractChipName = el => {
    const explicit = queryFirst(SELECTORS.chipName, el)?.textContent?.trim();
    if (explicit) return explicit;

    const titled = el.getAttribute('title') || el.querySelector('[title]')?.getAttribute('title');
    if (titled) return titled.trim();

    const described = [...el.querySelectorAll('[aria-describedby]')]
      .flatMap(node => (node.getAttribute('aria-describedby') || '').split(/\s+/)
        .map(id => document.getElementById(id)?.textContent?.trim()))
      .find(Boolean);
    if (described) return described;

    // Island file chips render a type badge (e.g. "TXT") and a filename span.
    const labelSpans = [...el.querySelectorAll('span')]
      .filter(span =>
        span.children.length === 0 &&
        span.getAttribute('aria-hidden') !== 'true' &&
        !span.closest('button, [role="progressbar"], [aria-hidden="true"]')
      )
      .map(span => (span.textContent || '').trim())
      .filter(Boolean);
    if (labelSpans.length) return labelSpans[labelSpans.length - 1];

    return el.querySelector('img')?.getAttribute('alt')?.trim() || '';
  };

  const extractChipAriaLabels = el => {
    const labels = [];
    const push = value => {
      const text = (value || '').trim();
      if (text && !labels.includes(text)) labels.push(text);
    };
    push(el.getAttribute('aria-label'));
    for (const node of el.querySelectorAll('[aria-label]')) {
      push(node.getAttribute('aria-label'));
    }
    return labels;
  };

  const listAttachmentChips = () => {
    const candidates = [];
    const form = findComposerForm();
    if (form) {
      for (const li of form.querySelectorAll('ul > li')) {
        if (
          isVisible(li) &&
          !li.closest('[contenteditable="true"], [role="menu"], [role="listbox"]') &&
          !li.parentElement?.closest('li')
        ) {
          candidates.push(li);
        }
      }
    }
    for (const el of document.querySelectorAll(SELECTORS.legacyChip)) {
      if (isVisible(el) && !el.parentElement?.closest(SELECTORS.legacyChip)) {
        if (!candidates.some(existing => existing === el || existing.contains(el) || el.contains(existing))) {
          candidates.push(el);
        }
      }
    }
    return candidates.map(el => ({
      name: extractChipName(el),
      aria_labels: extractChipAriaLabels(el),
      pending: !!el.querySelector(SELECTORS.chipPending) || hasIcon(el, 'progress_activity'),
      failed: !!el.querySelector(SELECTORS.chipError) || hasIcon(el, 'error', 'warning'),
    }));
  };

  // ---------------------------------------------------------------------------
  // 7. Operation dispatcher
  // ---------------------------------------------------------------------------
  switch (args.op) {
    case 'probe': {
      const identity = readAccountIdentity();
      const mBtn = findModelsButton();
      const modelButtonText = visibleText(mBtn) || null;
      const legacyPillText = visibleText(queryVisible(SELECTORS.legacyModelLabel)) || null;
      return {
        ready: document.readyState === 'complete',
        editor: !!findEditor(),
        has_draft: !!readEditorText().trim(),
        signed_in: isSignedIn(),
        signed_out: isSignedOut(),
        identity,
        label: identity,
        slot: readAccountSlot(),
        verification: isVerificationRequired(),
        temporary: isTemporaryChat(),
        generating: !!findStopButton(),
        url: location.origin + location.pathname,
        model: legacyPillText || modelButtonText,
        model_button: modelButtonText,
        uploads: findFileInputs().length > 0,
        models: !!mBtn,
        response_count: document.querySelectorAll(SELECTORS.responses).length,
      };
    }

    case 'target_rect': {
      switch (args.target) {
        case 'editor':
          return rectOf(findEditor());
        case 'send': {
          const el = findSendButton();
          return isEnabled(el) ? rectOf(el) : { ok: false };
        }
        case 'stop': {
          const el = findStopButton();
          return isEnabled(el) ? rectOf(el) : { ok: false };
        }
        case 'new_chat': {
          const el = findNewChatButton();
          return isEnabled(el) ? rectOf(el) : { ok: false, fallback: true };
        }
        case 'temporary': {
          if (isTemporaryChat()) return { ok: true, already_active: true };
          const btn = findTempButton();
          return isEnabled(btn) ? rectOf(btn.querySelector('button, a') || btn) : { ok: false };
        }
        case 'models_open': {
          const btn = findModelsButton();
          if (!isEnabled(btn)) return { ok: false };
          if (findModelMenu()) return { ok: true, already_open: true };
          return rectOf(btn);
        }
        case 'thinking_open': {
          const trigger = findThinkingTrigger();
          if (!trigger || !isEnabled(trigger)) return { ok: true, available: false };
          if (trigger.getAttribute('aria-expanded') === 'true') {
            return { ok: true, already_open: true, available: true };
          }
          return rectOf(trigger, { available: true });
        }
        case 'select': {
          const el = findMenuOptionElement(args.id, !!args.thinking);
          if (!isEnabled(el) || hasIcon(el, 'lock')) return { ok: false };
          return rectOf(el);
        }
        case 'uploads_open': {
          if (findFileInputs().length) return { ok: true, already_open: true };
          const btn = findUploadButton();
          if (!isEnabled(btn)) return { ok: false };
          if (btn.getAttribute('aria-expanded') === 'true' && !args.reset) {
            return { ok: true, already_open: true };
          }
          return rectOf(btn);
        }
        default:
          return { ok: false };
      }
    }

    case 'select_draft': {
      const el = findEditor();
      if (!el || findStopButton()) return { ok: false };
      el.focus();
      const range = document.createRange();
      range.selectNodeContents(el);
      const selection = window.getSelection();
      selection.removeAllRanges();
      selection.addRange(range);
      return { ok: true };
    }

    case 'prepare': {
      const el = findEditor();
      if (!el || findStopButton()) return { ok: false, reason: 'editor_unavailable' };
      if (readEditorText(el).trim()) return { ok: false, reason: 'composer_not_empty' };
      el.focus();
      return { ok: true };
    }

    case 'editor_focused': {
      const el = findEditor();
      if (!el) return { ok: false, focused: false };
      const isFocused = () => document.activeElement === el || el.contains(document.activeElement);
      if (isFocused()) return { ok: true, focused: true };
      return new Promise(resolve => {
        let done = false;
        let stableFrames = 0;
        let moved = false;
        let lastSig = '';
        const started = performance.now();
        const finish = () => {
          if (done) return;
          done = true;
          el.removeEventListener('focusin', onFocus);
          clearTimeout(timer);
          resolve({ ok: true, focused: isFocused() });
        };
        const onFocus = () => finish();
        el.addEventListener('focusin', onFocus, { once: true });
        const timer = setTimeout(finish, 400);
        const tick = () => {
          if (done) return;
          if (isFocused()) return finish();
          const r = el.getBoundingClientRect();
          const sig = `${Math.round(r.left)},${Math.round(r.top)},${Math.round(r.width)},${Math.round(r.height)}`;
          if (lastSig && sig !== lastSig) moved = true;
          stableFrames = sig === lastSig ? stableFrames + 1 : 0;
          lastSig = sig;
          if (stableFrames >= 2 && (moved || performance.now() - started >= 120)) return finish();
          requestAnimationFrame(tick);
        };
        requestAnimationFrame(tick);
      });
    }

    case 'read_input': {
      const el = findEditor();
      return { editor_found: !!el, text: el ? readEditorText(el) : '' };
    }

    case 'send': {
      const btn = findSendButton();
      if (!isEnabled(btn)) return { ok: false };
      btn.click();
      return { ok: true };
    }

    case 'stop': {
      const btn = findStopButton();
      if (!isEnabled(btn)) return { ok: false };
      btn.click();
      return { ok: true };
    }

    case 'new_chat': {
      const btn = findNewChatButton();
      if (isEnabled(btn)) {
        btn.click();
        return { ok: true };
      }
      const expand = findSideNavExpandButton();
      if (isEnabled(expand)) {
        expand.click();
        return { ok: false, expanding: true };
      }
      return { ok: false };
    }

    case 'temporary': {
      if (isTemporaryChat()) return { ok: true };
      const btn = findTempButton();
      if (!isEnabled(btn)) return { ok: false };
      (btn.querySelector('button, a') || btn).click();
      return { ok: true };
    }

    case 'models_open': {
      const btn = findModelsButton();
      if (!isEnabled(btn)) return { ok: false };
      if (!findModelMenu()) btn.click();
      return { ok: true };
    }

    case 'thinking_open': {
      const trigger = findThinkingTrigger();
      if (!trigger || !isEnabled(trigger)) return { ok: true, available: false };
      if (trigger.getAttribute('aria-expanded') !== 'true') trigger.click();
      return { ok: true, available: true };
    }

    case 'models':
      return listMenuOptions(!!args.thinking);

    case 'select': {
      const el = findMenuOptionElement(args.id, !!args.thinking);
      if (!isEnabled(el) || hasIcon(el, 'lock')) return { ok: false };
      el.click();
      return { ok: true };
    }

    case 'chips':
      return listAttachmentChips();

    case 'overlay_open':
      return !!(findModelMenu() || findThinkingMenu() || queryVisible(SELECTORS.overlayBackdrop));

    case 'uploads_open': {
      if (findFileInputs().length) return { ok: true };
      const btn = findUploadButton();
      if (!isEnabled(btn)) return { ok: false };
      if (btn.getAttribute('aria-expanded') === 'true') {
        if (args.reset) {
          btn.click();
          return { ok: false, resetting: true };
        }
        return { ok: true };
      }
      btn.click();
      return { ok: true };
    }

    case 'file_input': {
      const inputs = findFileInputs();
      const isImageAccept = accept => /image|\.(?:png|jpe?g|webp|gif)\b/i.test(accept || '');
      return (
        inputs.find(el => (args.image ? isImageAccept(el.accept) : !isImageAccept(el.accept))) ||
        inputs.find(el => !el.accept) ||
        null
      );
    }

    case 'media': {
      const responses = [...document.querySelectorAll(SELECTORS.responses)];
      const last = responses.at(-1);
      if (!last) return [];
      const seen = new Set();
      const out = [];
      for (const img of last.querySelectorAll(SELECTORS.generatedImages)) {
        const url = img.currentSrc || img.src;
        if (img.complete && img.naturalWidth > 128 && url && !seen.has(url)) {
          seen.add(url);
          out.push({ url });
        }
      }
      return out;
    }

    default:
      throw Error('unknown adapter operation');
  }
})
