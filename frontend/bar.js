'use strict';

(function () {
  const {
    formatCountdown,
    getDisplayPercent,
    wholePercent,
    windowLook,
    lastText,
    escapeHtml,
    NO_RESET_TEXT,
    formatObserved,
    missingWindows,
    emptyText,
    describeService,
    isAwaitingFirst,
    FIRST_TEXT,
    shownServices,
    createStateInbox,
    applyLook,
    renderServiceMark,
  } = window.UsageFormat;

  const pillEl = document.getElementById('bar-pill');
  const itemsEl = document.getElementById('bar-items');

  /** The window never gets wider than this. */
  const MAX_WIDTH = 920;

  let currentState = { snapshot: null, settings: null, taskbar: null };
  let activePointerId = null;
  let dragStarted = false;
  let startScreenX = 0;
  let startScreenY = 0;

  function renderAgentLead(def, showAgentName) {
    if (showAgentName) {
      return `<span class="svc-name ${def.key}"><span class="long">${def.title}</span><span class="short">${def.short}</span></span>`;
    }
    const look = currentState.taskbar?.barTheme;
    const ground = look === 'highContrast' ? getComputedStyle(pillEl).backgroundColor : null;
    return `<span class="svc-badge ${def.key}" aria-hidden="true">${renderServiceMark(def, 22, { look, ground }, render)}</span>`;
  }

  function resetNote(win, countdown) {
    if (!win) return '';
    return win.resetAtMs ? ` (${countdown} 후 초기화)` : ` (${NO_RESET_TEXT})`;
  }

  function renderSegment(def, svc, settings, nowMs, showAgentName) {
    const mode = settings?.displayMode || 'used';
    const compact = Boolean(settings?.barCompact);
    const showProgress = settings?.barShowProgress !== false;
    const leadHtml = renderAgentLead(def, showAgentName);

    const p5Used = svc.fiveHour?.usedPercent ?? null;
    const pwUsed = svc.weekly?.usedPercent ?? null;
    const p5Disp = getDisplayPercent(p5Used, mode);
    const pwDisp = getDisplayPercent(pwUsed, mode);
    const look5 = windowLook(p5Used, svc);
    const lookW = windowLook(pwUsed, svc);

    const showFiveHourRaw = settings?.showWindows?.fiveHour !== false;
    const showWeeklyRaw = settings?.showWindows?.weekly !== false;
    const showFiveHour = showFiveHourRaw || (!showFiveHourRaw && !showWeeklyRaw);
    const showWeekly = showWeeklyRaw || (!showFiveHourRaw && !showWeeklyRaw);

    // Next to a dash, an age would look like that of a value. Then only the time is told.
    const hasShown = Boolean((showFiveHour && svc.fiveHour) || (showWeekly && svc.weekly));
    const observed = formatObserved(def.key, settings, svc.observedAtMs, nowMs, hasShown);

    if (p5Disp === null && pwDisp === null) {
      const state = isAwaitingFirst(def.key, currentState, nowMs) ? FIRST_TEXT : `${svc.notice || svc.label} | ${observed}`;
      return `
        <div class="svc-seg" title="${escapeHtml(`${def.title}: ${state}`)}">
          ${leadHtml}
          <span class="offline-label">${escapeHtml(svc.label)}</span>
        </div>
      `;
    }

    const r5 = formatCountdown(svc.fiveHour?.resetAtMs, nowMs, { compact: true });
    const rw = formatCountdown(svc.weekly?.resetAtMs, nowMs, { compact: true });

    const val5Text = p5Disp !== null ? `${wholePercent(p5Used, mode)}%` : '—';
    const valWText = pwDisp !== null ? `${wholePercent(pwUsed, mode)}%` : '—';

    const fill5Width = p5Disp !== null ? Math.max(4, p5Disp) : 0;
    const fillWWidth = pwDisp !== null ? Math.max(4, pwDisp) : 0;

    const failed = svc.kind === 'error';
    const isLast = svc.lastMinutes !== null && hasShown;
    const minutes = `${svc.lastMinutes}분 전`;
    // Where the time until the reset is, or its age once the value is only the last one.
    const beside = (win, countdown) => {
      if (compact || !win) return '';
      if (isLast) return `<span class="metric-reset age last">${minutes}</span>`;
      return win.resetAtMs ? `<span class="metric-reset">${escapeHtml(countdown)}</span>` : '';
    };
    const tooltipParts = [failed ? `${def.title} (${svc.notice})` : def.title];
    const metricCols = [];

    if (showFiveHour) {
      tooltipParts.push(`5시간: ${val5Text}${resetNote(svc.fiveHour, r5)}`);
      metricCols.push(`
          <div class="metric-col">
            <span class="metric-pair">
              <span class="metric-tag">5h</span>
              <span class="metric-val ${look5}">${val5Text}</span>
              ${beside(svc.fiveHour, r5)}
            </span>
            ${showProgress ? `<div class="mini-track" aria-hidden="true"><div class="mini-fill ${look5} ${def.key}" style="width:${fill5Width}%"></div></div>` : ''}
          </div>`);
    }

    if (showWeekly) {
      tooltipParts.push(`주간: ${valWText}${resetNote(svc.weekly, rw)}`);
      metricCols.push(`
          <div class="metric-col">
            <span class="metric-pair">
              <span class="metric-tag">주</span>
              <span class="metric-val ${lookW}">${valWText}</span>
              ${beside(svc.weekly, rw)}
            </span>
            ${showProgress ? `<div class="mini-track" aria-hidden="true"><div class="mini-fill ${lookW} ${def.key}" style="width:${fillWWidth}%"></div></div>` : ''}
          </div>`);
    }

    const missing = missingWindows(def.key, currentState);
    for (const { name, text } of missing) {
      if (name === 'fiveHour' ? showFiveHour : showWeekly) tooltipParts.push(text);
    }
    tooltipParts.push(isLast ? lastText(svc.lastMinutes) : observed);
    const tooltip = tooltipParts.join(' | ');
    let age = failed && svc.lastMinutes === null ? '<span class="svc-age">이전 값</span>' : '';
    // Once for both, where the columns have no room for it. `bar.css` shows one or the other.
    if (isLast) age = `<span class="svc-age age last">${minutes}</span>`;

    return `
      <div class="svc-seg" title="${escapeHtml(tooltip)}">
        ${leadHtml}
        <div class="svc-metrics">
          ${metricCols.join('')}
        </div>
        ${age}
      </div>
    `;
  }

  function equalizeMetricColumns() {
    itemsEl.style.removeProperty('--metric-col-w');
    const pairs = itemsEl.querySelectorAll('.metric-pair');
    let maxW = 0;
    for (const pair of pairs) {
      const w = pair.getBoundingClientRect().width;
      if (w > maxW) maxW = w;
    }
    if (maxW > 0) {
      itemsEl.style.setProperty('--metric-col-w', `${Math.ceil(maxW)}px`);
    }
  }

  function syncBarWidth() {
    requestAnimationFrame(() => {
      pillEl.classList.remove('tight', 'narrow');
      equalizeMetricColumns();
      let rect = pillEl.getBoundingClientRect();
      if (rect.width > MAX_WIDTH) {
        pillEl.classList.add('tight');
        rect = pillEl.getBoundingClientRect();
      }
      if (rect.width > MAX_WIDTH) {
        pillEl.classList.add('narrow');
        equalizeMetricColumns();
        rect = pillEl.getBoundingClientRect();
      }
      const targetW = Math.ceil(rect.width);
      const targetH = currentState.taskbar?.barHeight || Math.ceil(rect.height);
      if (targetW > 40) {
        window.usageApi.resizeBar(targetW, targetH);
      }
    });
  }

  function render() {
    const { settings, taskbar } = currentState;
    const nowMs = Date.now();
    const isSmallTaskbar = taskbar?.sizeMode === 'small';
    const barHeight = Number(taskbar?.barHeight) || 48;
    const agentStyle = settings?.barAgentStyle || 'auto';
    const showAgentName = agentStyle === 'name' || (agentStyle === 'auto' && isSmallTaskbar);

    applyLook(taskbar, taskbar?.barTheme);
    document.documentElement.style.setProperty('--bar-height', `${barHeight}px`);
    pillEl.classList.toggle('compact', Boolean(settings?.barCompact));
    pillEl.classList.toggle('taskbar-small', isSmallTaskbar);
    pillEl.classList.toggle('no-progress', settings?.barShowProgress === false);

    itemsEl.innerHTML = settings
      ? shownServices(settings)
          .map((def) => renderSegment(def, describeService(def.key, currentState, nowMs), settings, nowMs, showAgentName))
          .join('') || `<span class="offline-label">${escapeHtml(emptyText(settings))}</span>`
      : '<span class="offline-label">...</span>';

    syncBarWidth();
  }

  function finishPointerDrag(shouldToggleOnClick) {
    if (activePointerId !== null) {
      try {
        if (pillEl.hasPointerCapture(activePointerId)) {
          pillEl.releasePointerCapture(activePointerId);
        }
      } catch {
        // Ignore if capture was already released
      }
    }
    const wasDragging = dragStarted;
    activePointerId = null;
    dragStarted = false;
    pillEl.classList.remove('dragging');
    if (wasDragging) {
      window.usageApi.endBarDrag();
    } else if (shouldToggleOnClick) {
      window.usageApi.togglePopup();
    }
  }

  // Pointer-capture drag (works reliably on non-focusable thin taskbar windows) + click-to-toggle popup
  pillEl.addEventListener('pointerdown', (e) => {
    if (e.button !== 0) return;
    activePointerId = e.pointerId;
    dragStarted = false;
    startScreenX = e.screenX;
    startScreenY = e.screenY;
    try {
      pillEl.setPointerCapture(e.pointerId);
    } catch {
      // Ignore if pointer capture is unavailable
    }
  });

  pillEl.addEventListener('pointermove', (e) => {
    if (activePointerId !== e.pointerId) return;
    if (currentState.settings?.barLocked) return;

    if (!dragStarted) {
      const dx = e.screenX - startScreenX;
      const dy = e.screenY - startScreenY;
      if (Math.hypot(dx, dy) < 4) return;
      dragStarted = true;
      pillEl.classList.add('dragging');
      window.usageApi.startBarDrag();
    }

    window.usageApi.updateBarDrag();
  });

  pillEl.addEventListener('pointerup', (e) => {
    if (activePointerId !== e.pointerId) return;
    finishPointerDrag(e.button === 0);
  });

  pillEl.addEventListener('pointercancel', (e) => {
    if (activePointerId !== e.pointerId) return;
    finishPointerDrag(false);
  });

  pillEl.addEventListener('lostpointercapture', (e) => {
    if (activePointerId !== e.pointerId) return;
    finishPointerDrag(false);
  });

  pillEl.addEventListener('pointerenter', () => {
    pillEl.classList.add('is-hovered');
  });

  pillEl.addEventListener('pointerleave', () => {
    pillEl.classList.remove('is-hovered');
  });

  window.addEventListener('blur', () => {
    pillEl.classList.remove('is-hovered');
  });

  pillEl.addEventListener('contextmenu', (e) => {
    e.preventDefault();
    pillEl.classList.remove('is-hovered');
    window.usageApi.openBarContextMenu();
  });

  pillEl.addEventListener('keydown', (e) => {
    if (e.key === 'Enter' || e.key === ' ') {
      e.preventDefault();
      window.usageApi.togglePopup();
    }
  });

  const inbox = createStateInbox((payload) => {
    currentState = payload;
    render();
  });
  window.usageApi.onStateUpdate(inbox.event);
  inbox.answer(window.usageApi.getState());

  // Update countdown strings smoothly without hitting network
  setInterval(render, 15000);
})();
