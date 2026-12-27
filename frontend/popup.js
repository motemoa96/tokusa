'use strict';

(function () {
  const {
    formatCountdown,
    formatResetTime,
    formatUpdatedAgo,
    getDisplayPercent,
    wholePercent,
    windowLook,
    escapeHtml,
    SERVICES,
    WINDOWS,
    RESUME_TEXT,
    usesCli,
    nextQuery,
    heldText,
    isUnasked,
    refreshesItself,
    NO_RESET_TEXT,
    formatObserved,
    isLastLine,
    saveWarningLines,
    errorText,
    emptyText,
    missingWindows,
    syncChoice,
    serviceLines,
    CLAUDE_GUIDE,
    awaitsFirstLimits,
    describeService,
    shownServices,
    createStateInbox,
    createWaitCheck,
    applyLook,
    renderServiceMark,
  } = window.UsageFormat;

  /** Above and below the shell together, as in popup.css. */
  const BODY_PADDING = 12;
  /** With less than this below the warnings, they scroll as well. */
  const LEAST_ROOM = 160;

  const shellEl = document.getElementById('app');
  const dashboardEl = document.getElementById('dashboard-view');
  const settingsEl = document.getElementById('settings-view');
  const updatedAgoEl = document.getElementById('updated-ago');
  const settingsNoticeEl = document.getElementById('settings-notice');
  const viewEl = document.getElementById('view');

  const brandDotEl = document.getElementById('brand-dot');
  const btnMode = document.getElementById('btn-mode');
  const syncEl = document.getElementById('sync');
  const syncTipEl = document.getElementById('sync-tip');
  const btnRefresh = document.getElementById('btn-refresh');
  const btnPin = document.getElementById('btn-pin');
  const btnSettings = document.getElementById('btn-settings');
  const btnBack = document.getElementById('btn-back');
  const btnAlignLeft = document.getElementById('btn-align-left');
  const btnAlignRight = document.getElementById('btn-align-right');
  const btnQuit = document.getElementById('btn-quit');

  const optBarVisible = document.getElementById('opt-bar-visible');
  const optBarLocked = document.getElementById('opt-bar-locked');
  const optBarCompact = document.getElementById('opt-bar-compact');
  const optBarProgress = document.getElementById('opt-bar-progress');
  const optBarTransparent = document.getElementById('opt-bar-transparent');
  const optWin5h = document.getElementById('opt-win-5h');
  const optWinWeekly = document.getElementById('opt-win-weekly');
  const optDisplayMode = document.getElementById('opt-display-mode');
  const optAgentStyle = document.getElementById('opt-agent-style');
  const optTheme = document.getElementById('opt-theme');
  const optAutoLaunch = document.getElementById('opt-auto-launch');
  const runCheckEl = document.getElementById('run-check');
  const btnRunCheck = document.getElementById('btn-run-check');
  const runNoticeEl = document.getElementById('run-notice');
  /** An element of the settings that belongs to one service. */
  const own = (name, key) => document.getElementById(`${name}-${key}`);

  let currentState = { snapshot: null, settings: null };
  let showingSettings = false;
  let pinned = false;
  /** Whose explanation before connecting is open, and what the last action said about a service. */
  let explaining = null;
  /** The source of Claude that was picked while the other one is connected, until that is confirmed. */
  let switchingTo = null;
  const notices = {};

  const SETTINGS_STATE_TEXT = {
    corrupt:
      '설정 파일이 손상되어 기본 설정으로 시작했습니다. 자동 조회는 꺼 두었습니다. 설정을 바꾸면 손상된 파일은 settings.corrupt.json으로 보관합니다.',
    unreadable: '설정 파일을 읽을 수 없습니다. 자동 조회를 꺼 두었고, 파일은 바꾸지 않습니다.',
    unsupported: '다른 버전에서 만든 설정 파일입니다. 자동 조회를 꺼 두었고, 파일은 바꾸지 않습니다.',
    unavailable: '설정을 저장할 수 없습니다. 설정 폴더와 settings.json의 쓰기 권한, 읽기 전용 속성을 확인하세요. 자동 조회를 꺼 두었고, 바꾼 설정은 저장되지 않습니다.',
  };
  const RUN_STATE_TEXT = {
    conflict: "시작 항목 'tokusa'가 이 앱의 현재 위치와 다르게 등록되어 있어 바꾸지 않습니다.",
    unknown: 'Windows 시작 항목의 상태를 확인하지 못했습니다.',
  };
  const RUN_ANSWER_TEXT = {
    notOurs: '다른 프로그램의 등록이라 바꾸지 않습니다. Windows 설정의 시작 앱에서 확인하세요.',
    changedMeanwhile: '확인하는 동안 등록이 바뀌어 그대로 두었습니다. 다시 확인하세요.',
    failed: '시작 항목을 확인하거나 바꾸지 못했습니다.',
  };

  const INTERVALS = [
    [90, '90초'],
    [180, '3분'],
    [300, '5분 (기본)'],
    [600, '10분'],
  ];

  const CLI_NOTES = [
    '연결하면 한 번 조회합니다. 직전 조회가 끝난 지 65초가 안 됐다면 이번 조회는 건너뛰고 나중에도 보충하지 않습니다. 자동 갱신은 꺼져 있습니다.',
    '필요한 환경 변수만 골라 전달합니다. 회사 프록시나 인증 설정이 빠지면 안 되는 환경에서는 연결하지 마세요. 다른 계정으로 바꾸기 전에는 먼저 연결을 해제하세요.',
  ];
  // What the user reads before a service is connected.
  const EXPLANATION = {
    statusline: [
      'tokusa는 Claude Code를 실행하지 않고 설정이나 로그인 파일도 열지 않습니다. 직접 등록한 상태줄 명령이 받은 사용률과 리셋 시각만 이 PC의 파일(%LOCALAPPDATA%\\tokusa\\claude-limits.json)에 저장하고, 연결을 해제하면 지웁니다.',
      '계정이나 세션은 구분하지 않습니다.',
    ],
    claudeCli: [
      '설치된 Claude Code(claude.exe)를 실행해 한도만 조회합니다. CLI가 자신의 로그인으로 Anthropic 서버에 접속합니다.',
      '설치한 CLI가 자신의 로그인과 설정을 사용합니다. 프록시 인증 정보가 전달될 수 있으며 백그라운드 작업이나 다른 프로그램 실행이 생길 수 있습니다. 조직의 통신 조건을 확인할 수 없으면 연결하지 마세요.',
      '연결한 뒤 [지금 동기화]를 누르거나 자동 갱신을 켜세요.',
      CLI_NOTES[1],
    ],
    codex: [
      '설치된 Codex CLI(codex.exe)를 실행해 한도만 조회합니다. CLI가 자신의 로그인으로 OpenAI 서버에 접속합니다.',
      '설치한 CLI가 자신의 로그인과 설정을 사용합니다. 프록시 인증 정보가 전달될 수 있으며 설정에 따라 외부 공급자 통신, 플러그인 초기화, 백그라운드 작업이나 다른 프로그램 실행이 생길 수 있습니다. 기본 ChatGPT 구성이 아니거나 조직의 통신 조건을 확인할 수 없으면 Codex를 연결하지 마세요.',
      ...CLI_NOTES,
    ],
    antigravity: [
      '설치된 Antigravity CLI(agy.exe)를 실행해 한도만 조회합니다. CLI가 자신의 로그인으로 Google 서버에 접속합니다.',
      '설치한 CLI가 자신의 로그인과 설정을 사용합니다. 프록시 인증 정보가 전달될 수 있으며 백그라운드 작업이나 다른 프로그램 실행이 생길 수 있습니다. 조직의 통신 조건을 확인할 수 없으면 연결하지 마세요.',
      'tokusa가 조회할 때만 CLI의 자동 업데이트를 끕니다(AGY_CLI_DISABLE_AUTO_UPDATE=true). 직접 실행할 때의 설정은 바꾸지 않습니다.',
      ...CLI_NOTES,
    ],
  };

  const CLAUDE_SOURCE_TEXT = {
    choice: '터미널에서는 상태줄을 쓸 수 있습니다. 채팅만 사용한다면 CLI 조회를 선택하세요.',
    cli: '설치한 Claude Code로 한도를 확인합니다. 조회할 때마다 설정 파일과 백업이 바뀔 수 있습니다. 다른 세션과 동시에 저장할 때의 안전성은 확인되지 않았습니다.',
    policy: '외부 앱이 Claude Code를 주기적으로 실행해도 되는지는 공식 문서에 분명히 나와 있지 않습니다. Anthropic에 허용 여부를 확인받지 않았습니다.',
    toCli:
      'CLI 조회에서는 상태줄 수치 파일을 읽지 않습니다. 등록한 상태줄 명령은 계속 실행되며 파일에 기록할 수 있습니다. README.md의 ‘Claude 상태줄 등록과 되돌리기’에서 원래 설정으로 되돌리는 방법을 확인하세요.',
    anyway: '기존 연결을 끕니다. 변경한 뒤 다시 연결하세요.',
    newer: '이 Claude Code 버전에서는 동작을 확인하지 않았습니다. 확인된 버전은 2.1.358입니다.',
  };

  // How to register the status line is told in the README only.
  const CLAUDE_GUIDE_PLACES = ['title', 'text', 'end'].map((part) => `<p id="conn-guide-${part}" class="setting-help"></p>`).join('');

  // The badge of a last value has only its words.
  const BADGE_ICON = { ok: '●', loading: '○', idle: '○', disabled: '○', hold: '!', error: '✕' };

  // The parts of the settings that every service has. Fixed texts only, and made only once, so that
  // nothing that is open or focused is replaced.
  const button = (name, key, text) =>
    `<button id="${name}-${key}" class="small-btn" type="button">${text}</button>`;

  const explanationOf = (name) => EXPLANATION[name].map((text) => `<p>${escapeHtml(text)}</p>`).join('');

  /** Below the title of Claude: where its numbers come from, and what changing that means. */
  const claudeSourceRows = () => `
        <div class="setting-row">
          <label for="opt-source-claude">연결 방식</label>
          <select id="opt-source-claude" class="select-input" aria-describedby="source-help-claude">
            <option value="statusline">상태줄(기본)</option>
            <option value="cli">CLI 조회</option>
          </select>
        </div>
        <p id="source-help-claude" class="setting-help">${CLAUDE_SOURCE_TEXT.choice}</p>
        <p id="source-cli-claude" class="setting-help">${CLAUDE_SOURCE_TEXT.cli}</p>
        <div id="switch-panel-claude" class="conn-panel hidden" role="group" aria-label="연결 방식 전환">
          <p id="switch-text-claude" role="status"></p>
          <p>${CLAUDE_SOURCE_TEXT.anyway}</p>
          <span class="btn-group">
            ${button('switch-cancel', 'claude', '취소')}
            ${button('switch-go', 'claude', '전환')}
          </span>
        </div>`;

  function connectionRow({ key, title }) {
    const isClaude = key === 'claude';
    const explanation = isClaude
      ? `<div id="conn-text-statusline" class="conn-panel">${explanationOf('statusline')}</div><div id="conn-text-cli" class="conn-panel">${explanationOf('claudeCli')}</div>`
      : explanationOf(key);
    const intervals = INTERVALS.map(([seconds, text]) => `<option value="${seconds}">${text}</option>`).join('');
    return `
      <div class="conn" role="group" aria-label="${title}">
        <div class="setting-row">
          <span class="conn-title">${title}<span id="conn-state-${key}" class="conn-state"></span></span>
          <span class="btn-group">
            ${button('conn-open', key, '연결')}
            ${button('conn-pick', key, '파일 선택')}
            ${button('conn-reset', key, '위치 재설정')}
            ${button('conn-off', key, '연결 해제')}
          </span>
        </div>${isClaude ? claudeSourceRows() : ''}
        <p id="conn-notice-${key}" class="setting-note" role="status"></p>
        <div id="conn-panel-${key}" class="conn-panel hidden">
          ${explanation}
          <span class="btn-group">
            ${button('conn-go', key, `${title} 연결`)}
            ${button('conn-go-pick', key, '파일을 골라 연결')}
            ${button('conn-cancel', key, '취소')}
          </span>
        </div>
        <div id="conn-refresh-${key}" class="setting-row">
          <label class="chip-check"><input id="opt-auto-refresh-${key}" type="checkbox"> 자동 갱신</label>
          <select id="opt-interval-${key}" class="select-input" aria-label="${title} 갱신 간격">${intervals}</select>
        </div>
        ${isClaude ? `<p id="source-policy-claude" class="setting-help">${CLAUDE_SOURCE_TEXT.policy}</p>${CLAUDE_GUIDE_PLACES}` : ''}
      </div>`;
  }

  function trayRow({ key, title }) {
    const windows = WINDOWS.map(
      ([name, label]) => `<option id="opt-tray-${name}-${key}" value="${name}">${label}</option>`
    ).join('');
    return `
      <div>
        <div class="setting-row">
          <label for="opt-tray-${key}">${title}</label>
          <select id="opt-tray-${key}" class="select-input" aria-describedby="tray-note-${key}">
            <option value="auto">기본 (더 많이 쓴 쪽)</option>${windows}
          </select>
        </div>
        <p id="tray-note-${key}" class="setting-note"></p>
      </div>`;
  }

  document.getElementById('connection-rows').innerHTML = SERVICES.map(connectionRow).join('');
  document.getElementById('tray-rows').innerHTML = SERVICES.map(trayRow).join('');
  document.getElementById('service-chips').innerHTML = SERVICES.map(
    ({ key, title }) => `<label class="chip-check"><input id="opt-svc-${key}" type="checkbox"> ${title}</label>`
  ).join('');

  function statusBadge(svc) {
    const icon = BADGE_ICON[svc.kind];
    return `<span class="status-tag ${svc.kind}">${icon ? `<span aria-hidden="true">${icon}</span>` : ''}${escapeHtml(svc.label)}</span>`;
  }

  function renderWindowRow(serviceKey, label, win, svc, mode, nowMs) {
    if (!win) {
      return `
        <div class="window-block">
          <div class="window-top">
            <span class="window-label">${escapeHtml(label)}</span>
            <span class="window-pct unknown">—</span>
          </div>
          <div class="progress-track" role="progressbar" aria-label="${escapeHtml(label)}" aria-valuemin="0" aria-valuemax="100" aria-valuetext="값 없음">
            <div class="progress-fill unknown" style="width:0%"></div>
          </div>
        </div>
      `;
    }

    const used = win.usedPercent;
    const disp = getDisplayPercent(used, mode);
    const shown = wholePercent(used, mode);
    const look = windowLook(used, svc);
    const countdown = formatCountdown(win.resetAtMs, nowMs);
    const resetExact = formatResetTime(win.resetAtMs, nowMs);

    return `
      <div class="window-block">
        <div class="window-top">
          <span class="window-label">${escapeHtml(label)}</span>
          <span class="window-pct ${look}">${shown}%</span>
        </div>
        <div class="progress-track" role="progressbar" aria-label="${escapeHtml(label)}" aria-valuemin="0" aria-valuemax="100" aria-valuenow="${shown}">
          <div class="progress-fill ${look} ${serviceKey}" style="width:${disp}%"></div>
        </div>
        <div class="window-meta">
          <span class="reset-countdown">${win.resetAtMs ? `초기화: ${escapeHtml(countdown)}` : NO_RESET_TEXT}</span>
          <span>${win.resetAtMs ? escapeHtml(resetExact) : ''}</span>
        </div>
      </div>
    `;
  }

  function resolveVisibleWindows(settings) {
    const showFiveHour = settings?.showWindows?.fiveHour !== false;
    const showWeekly = settings?.showWindows?.weekly !== false;
    if (!showFiveHour && !showWeekly) {
      return { showFiveHour: true, showWeekly: true };
    }
    return { showFiveHour, showWeekly };
  }

  function renderCard(service, svc, mode, nowMs, settings) {
    const { key, title } = service;
    const look = currentState.taskbar?.popupTheme;
    const ground = look === 'highContrast' ? getComputedStyle(shellEl).backgroundColor : null;
    const logoHtml = renderServiceMark(service, 18, { look, ground }, render);

    const { showFiveHour, showWeekly } = resolveVisibleWindows(settings);
    const hasData = Boolean(svc.fiveHour || svc.weekly);
    const isFirst = isUnasked(key, currentState);

    const windowRows = [];
    if (showFiveHour) {
      windowRows.push(renderWindowRow(key, '5시간 초기화', svc.fiveHour, svc, mode, nowMs));
    }
    if (showWeekly) {
      windowRows.push(renderWindowRow(key, '주간 초기화', svc.weekly, svc, mode, nowMs));
    }

    const windowsHtml =
      (hasData || isFirst) && windowRows.length > 0
        ? `<div class="windows">${windowRows.join('')}</div>`
        : '';

    const guideHtml = key === 'claude' && awaitsFirstLimits(currentState)
      ? `<div class="notice-box info"><strong>${escapeHtml(CLAUDE_GUIDE.waitingTitle)}</strong><p>${escapeHtml(CLAUDE_GUIDE.waiting)}</p></div>`
      : '';

    // On hold, the notice above the cards already says what to do.
    const noticeHtml = svc.notice && svc.kind !== 'hold'
      ? `<div class="notice-box ${svc.kind === 'error' ? 'error' : 'info'}">${escapeHtml(svc.notice)}</div>`
      : '';

    const lines = serviceLines(key, currentState, nowMs).filter((line) => line !== svc.label);
    const isLast = svc.lastMinutes !== null;
    if (svc.kind !== 'hold' && !isLast && !isFirst) lines.push(formatObserved(key, settings, svc.observedAtMs, nowMs));
    if (key === 'antigravity' && hasData) lines.push('그룹 중 최대 사용률');
    const linesHtml = lines
      .map((line) => `<li${isLastLine(line, svc) ? ' class="last"' : ''}>${escapeHtml(line)}</li>`)
      .join('');

    return `
      <article class="service-card">
        <div class="card-head">
          <div class="card-title-wrap">
            <span class="service-icon ${key}" aria-hidden="true">${logoHtml}</span>
            <span class="service-name">${title}${key === 'claude' && usesCli(key, settings) ? ' · CLI 조회' : ''}</span>
          </div>
          ${statusBadge(svc)}
        </div>
        ${windowsHtml}
        ${guideHtml}
        ${noticeHtml}
        ${linesHtml ? `<ul class="card-lines">${linesHtml}</ul>` : ''}
      </article>
    `;
  }

  function syncSettingsForm(settings) {
    if (!settings) return;
    optBarVisible.checked = Boolean(settings.barVisible);
    optBarLocked.checked = Boolean(settings.barLocked);
    optBarCompact.checked = Boolean(settings.barCompact);
    optBarProgress.checked = settings.barShowProgress !== false;
    optBarTransparent.checked = settings.transparentMiniBar === true;
    const isAutoPos = !settings.barPosition;
    btnAlignLeft.classList.toggle('active', isAutoPos && settings.barAlign === 'left');
    btnAlignRight.classList.toggle('active', isAutoPos && settings.barAlign !== 'left');
    for (const service of SERVICES) {
      own('opt-svc', service.key).checked = settings.showServices?.[service.key] !== false;
      syncConnection(service, settings);
      syncTrayChoice(service.key, settings);
    }
    syncClaudeGuide(settings);
    const { showFiveHour, showWeekly } = resolveVisibleWindows(settings);
    optWin5h.checked = showFiveHour;
    optWinWeekly.checked = showWeekly;
    optDisplayMode.value = settings.displayMode || 'used';
    optAgentStyle.value = settings.barAgentStyle || 'auto';
    optTheme.value = settings.theme || 'system';
    optAutoLaunch.checked = Boolean(settings.autoLaunch);
    // Neither on nor off, as far as this app can tell.
    optAutoLaunch.indeterminate = Boolean(RUN_STATE_TEXT[settings.runState]);
    runCheckEl.classList.toggle('hidden', settings.runState !== 'conflict');
  }

  const setText = (el, text) => {
    // Assign only on change so that screen readers do not repeat the same message.
    if (el.textContent !== text) el.textContent = text;
  };

  function connectionState({ key }, settings) {
    if (settings.enabledServices?.[key] !== true) return '연결 안 됨';
    const setup = settings.cliSetup?.[key];
    if (setup === 'discoverOnce') return '첫 동기화 때 설치 위치를 새로 찾습니다';
    if (setup === 'chooseRequired') return '설치 위치를 선택해야 합니다';
    if (settings.showServices?.[key] !== false) return '연결됨';
    if (!usesCli(key, settings)) return '연결됨 · 화면에서만 숨김 (기록은 계속)';
    return !refreshesItself(key, settings)
      ? '연결됨 · 화면에서만 숨김 (자동 갱신 꺼짐)'
      : '연결됨 · 화면에서만 숨김 (조회는 계속)';
  }

  function syncConnection(service, settings) {
    const { key } = service;
    const cli = usesCli(key, settings);
    const on = settings.enabledServices?.[key] === true;
    const setup = on ? settings.cliSetup?.[key] : null;
    if (on && explaining === key) explaining = null;
    const show = (name, visible) => own(name, key).classList.toggle('hidden', !visible);
    setText(own('conn-state', key), connectionState(service, settings));
    show('conn-open', !on);
    show('conn-off', on);
    show('conn-panel', explaining === key);
    own('conn-open', key).setAttribute('aria-expanded', String(explaining === key));
    show('conn-reset', cli && on && !setup);
    show('conn-pick', cli && on && setup !== 'discoverOnce');
    show('conn-go-pick', cli);
    show('conn-refresh', cli && (on || key === 'claude'));
    own('opt-auto-refresh', key).checked = refreshesItself(key, settings);
    own('opt-interval', key).value = String(settings.refreshIntervalSec?.[key] || 300);
    if (key === 'claude') syncClaudeSource(settings, on, cli);
    const next = on ? nextQuery(key, currentState) : null;
    // What is in the way is settled here, so it is told here too.
    const obstacle = next?.isBlocked && currentState.snapshot?.services?.[key]?.errorCode;
    const lasting = [obstacle && errorText(obstacle), next && heldText(next)].filter(Boolean).join('\n');
    setText(own('conn-notice', key), notices[key] || lasting);
  }

  function syncClaudeSource(settings, on, cli) {
    const source = cli ? 'cli' : 'statusline';
    if (!on || switchingTo === source) switchingTo = null;
    const show = (id, visible) => document.getElementById(id).classList.toggle('hidden', !visible);
    own('opt-source', 'claude').value = switchingTo ?? source;
    show('source-cli-claude', cli);
    show('switch-panel-claude', switchingTo !== null);
    setText(own('switch-text', 'claude'), switchingTo === 'cli' ? CLAUDE_SOURCE_TEXT.toCli : '');
    show('conn-text-statusline', !cli);
    show('conn-text-cli', cli);
    show('source-policy-claude', cli);
    // Before it is connected there is nothing to turn on.
    own('opt-auto-refresh', 'claude').disabled = !on;
    own('opt-interval', 'claude').disabled = !on || !refreshesItself('claude', settings);
  }

  function syncClaudeGuide(settings) {
    const on = settings.enabledServices?.claude === true;
    const waiting = awaitsFirstLimits(currentState);
    const { connect, waitingTitle, connected, disconnect } = CLAUDE_GUIDE;
    const isStatusLine = !usesCli('claude', settings);
    setText(own('conn-guide', 'title'), waiting ? waitingTitle : '');
    setText(own('conn-guide', 'text'), !isStatusLine ? '' : waiting ? CLAUDE_GUIDE.waiting : on ? connected : connect);
    setText(own('conn-guide', 'end'), isStatusLine && on ? disconnect : '');
  }

  function syncTrayChoice(key, settings) {
    const chosen = settings.trayWindowByService?.[key] || 'auto';
    const missing = missingWindows(key, currentState);
    for (const [name] of WINDOWS) {
      own(`opt-tray-${name}`, key).disabled = missing.some((window) => window.name === name);
    }
    own('opt-tray', key).value = chosen;
    const lines = missing.map(({ text }) => text);
    if (missing.some(({ name }) => name === chosen)) lines.push('현재는 기본 기준으로 표시 중입니다');
    setText(own('tray-note', key), lines.join('\n'));
  }

  function renderSettingsNotice(settings) {
    const { settingsState, resumeRequired, runState, saveWarning } = settings || {};
    const ready = settingsState === 'ready';
    const text = [
      SETTINGS_STATE_TEXT[settingsState],
      ready && resumeRequired && syncChoice(currentState).possible && RESUME_TEXT,
      !ready && runState === 'on' && '설정 파일을 읽지 못했지만 시작 항목은 남아 있습니다.',
      RUN_STATE_TEXT[runState],
      ...saveWarningLines(saveWarning),
    ]
      .filter(Boolean)
      .join('\n');
    setText(settingsNoticeEl, text);
    settingsNoticeEl.classList.toggle('hidden', !text);
  }

  /** Asks for a window in which everything fits. If there is no room for that, the part below the
   *  warnings scrolls, and if even that would be too small, the warnings scroll with it. */
  function syncPopupHeight() {
    requestAnimationFrame(() => {
      const page = showingSettings ? settingsEl : dashboardEl;
      const scrolled = viewEl.scrollTop;
      viewEl.classList.remove('tight');
      const shell = shellEl.getBoundingClientRect().height;
      const fixed = shell - viewEl.clientHeight + viewEl.scrollHeight - page.offsetHeight;
      const wanted = Math.min(page.scrollHeight, parseFloat(getComputedStyle(page).maxHeight));
      const room = window.innerHeight - BODY_PADDING - fixed;
      viewEl.classList.toggle('tight', room < Math.min(wanted, LEAST_ROOM));
      viewEl.scrollTop = scrolled;
      window.usageApi.resizePopup(Math.ceil(fixed + wanted) + BODY_PADDING);
    });
  }

  function headerText(services, settings, mode, nowMs) {
    if (!settings) return '데이터 불러오는 중...';
    if (settings.settingsState !== 'ready' || settings.resumeRequired) return '자동 조회 꺼짐';
    if (!services.length) return emptyText(settings);
    const observed = Math.max(...services.map(({ svc }) => svc.observedAtMs ?? 0));
    const basis = mode === 'remaining' ? '잔여 % 기준' : '사용 % 기준';
    return `${observed ? formatUpdatedAgo(observed, nowMs) : '관측 없음'} · ${basis}`;
  }

  function syncRefreshButton(nowMs) {
    const { possible, running, none, text } = syncChoice(currentState, nowMs);
    btnRefresh.classList.toggle('spinning', running);
    btnRefresh.setAttribute('aria-disabled', String(!possible));
    setText(syncTipEl, text);
    brandDotEl.classList.toggle('off', none);
  }

  function renderDashboard(services, settings, mode, nowMs) {
    const cards = services.map(({ service, svc }) => renderCard(service, svc, mode, nowMs, settings)).join('');
    if (cards) return cards;
    const text = emptyText(settings);
    const none = syncChoice(currentState, nowMs).none;
    return `<p class="empty-text">${escapeHtml(text)}</p>
      <button class="small-btn empty-btn" type="button" data-open-settings>${none ? '서비스 연결' : '설정 열기'}</button>`;
  }

  let drawn = '';

  function render() {
    const { settings } = currentState;
    const nowMs = Date.now();
    const mode = settings?.displayMode || 'used';
    const services = shownServices(settings).map((service) => ({
      service,
      svc: describeService(service.key, currentState, nowMs),
    }));

    applyLook(currentState.taskbar, currentState.taskbar?.popupTheme);
    btnMode.textContent = mode === 'remaining' ? '잔여량' : '사용량';
    updatedAgoEl.textContent = headerText(services, settings, mode, nowMs);

    // Behind the settings too, so that a hidden service does not stay in the page.
    if (settings) {
      const html = renderDashboard(services, settings, mode, nowMs);
      if (html !== drawn) dashboardEl.innerHTML = html;
      drawn = html;
    }
    syncRefreshButton(nowMs);

    syncSettingsForm(settings);
    renderSettingsNotice(settings);
    syncPopupHeight();
  }

  function setSettingsVisible(visible) {
    showingSettings = visible;
    switchingTo = null;
    dashboardEl.classList.toggle('hidden', visible);
    settingsEl.classList.toggle('hidden', !visible);
    btnSettings.setAttribute('aria-pressed', String(visible));
    render();
  }

  // Event listeners
  btnMode.addEventListener('click', () => {
    const nextMode = currentState.settings?.displayMode === 'used' ? 'remaining' : 'used';
    window.usageApi.updateSettings({ displayMode: nextMode });
  });

  btnRefresh.addEventListener('click', async () => {
    if (btnRefresh.getAttribute('aria-disabled') === 'true') return;
    await inbox.answer(window.usageApi.refresh());
  });

  // The explanation of the button: there while the mouse is on either of them, or the keyboard on the
  // button. `title` would leave out the keyboard.
  let [pointed, focused] = [false, false];
  const showSyncTip = (on) => syncTipEl.classList.toggle('hidden', !on);
  syncEl.addEventListener('mouseenter', () => {
    pointed = true;
    showSyncTip(true);
  });
  syncEl.addEventListener('mouseleave', () => {
    pointed = false;
    if (!focused) showSyncTip(false);
  });
  btnRefresh.addEventListener('focus', () => {
    focused = btnRefresh.matches(':focus-visible');
    if (focused) showSyncTip(true);
  });
  btnRefresh.addEventListener('blur', () => {
    focused = false;
    if (!pointed) showSyncTip(false);
  });
  // The popup can be hidden under the mouse, which then never leaves.
  window.addEventListener('blur', () => {
    pointed = false;
    showSyncTip(false);
  });

  btnPin.addEventListener('click', () => {
    pinned = !pinned;
    btnPin.setAttribute('aria-pressed', String(pinned));
    window.usageApi.setPopupPinned(pinned);
  });

  btnSettings.addEventListener('click', () => setSettingsVisible(!showingSettings));
  btnBack.addEventListener('click', () => setSettingsVisible(false));
  btnAlignLeft.addEventListener('click', () => window.usageApi.alignBar('left'));
  btnAlignRight.addEventListener('click', () => window.usageApi.alignBar('right'));
  btnQuit.addEventListener('click', () => window.usageApi.quitApp());

  optBarVisible.addEventListener('change', () => window.usageApi.updateSettings({ barVisible: optBarVisible.checked }));
  optBarLocked.addEventListener('change', () => window.usageApi.updateSettings({ barLocked: optBarLocked.checked }));
  optBarCompact.addEventListener('change', () => window.usageApi.updateSettings({ barCompact: optBarCompact.checked }));
  optBarProgress.addEventListener('change', () =>
    window.usageApi.updateSettings({ barShowProgress: optBarProgress.checked })
  );
  optBarTransparent.addEventListener('change', () =>
    window.usageApi.updateSettings({ transparentMiniBar: optBarTransparent.checked })
  );
  optDisplayMode.addEventListener('change', () => window.usageApi.updateSettings({ displayMode: optDisplayMode.value }));
  optAgentStyle.addEventListener('change', () => window.usageApi.updateSettings({ barAgentStyle: optAgentStyle.value }));
  optTheme.addEventListener('change', () => window.usageApi.updateSettings({ theme: optTheme.value }));
  optAutoLaunch.addEventListener('change', () => window.usageApi.updateSettings({ autoLaunch: optAutoLaunch.checked }));

  // Opening an explanation makes the page longer. This event does not bubble.
  settingsEl.addEventListener('toggle', syncPopupHeight, true);
  // Another monitor, another scale, or a line of the warnings that wraps differently.
  window.addEventListener('resize', syncPopupHeight);
  new ResizeObserver(syncPopupHeight).observe(settingsNoticeEl);

  btnRunCheck.addEventListener('click', async () => {
    setText(runNoticeEl, '');
    const answer = await window.usageApi.checkRunEntry().catch(() => 'failed');
    setText(runNoticeEl, RUN_ANSWER_TEXT[answer] ?? '');
    syncPopupHeight();
  });

  dashboardEl.addEventListener('click', (e) => {
    if (e.target.closest('[data-open-settings]')) setSettingsVisible(true);
  });

  /** Runs something that may ask the user in a native window, and tells what became of it. */
  async function settle(key, request) {
    notices[key] = '';
    explaining = null;
    render();
    const result = await request().catch(() => ({ ok: false, notice: 'unavailable' }));
    if (!result.ok && result.notice) {
      notices[key] =
        result.notice === 'notSaved' ? '위치를 저장하지 못해 이전 상태를 유지합니다' : errorText(result.notice);
    } else if (result.notice === 'newerVersion') {
      notices[key] = CLAUDE_SOURCE_TEXT.newer;
    }
    render();
  }

  // Only the switch that was used is sent: the others here may be older than the saved settings.
  for (const { key } of SERVICES) {
    const on = (name, type, run) => own(name, key).addEventListener(type, run);
    const update = (part, value) => window.usageApi.updateSettings({ [part]: { [key]: value } });
    const explain = (open) => {
      notices[key] = '';
      explaining = open ? key : null;
      render();
    };
    const connect = (pick) => settle(key, () => window.usageApi.connectService(key, pick));
    on('opt-svc', 'change', () => update('showServices', own('opt-svc', key).checked));
    on('opt-tray', 'change', () => update('trayWindowByService', own('opt-tray', key).value));
    on('conn-open', 'click', () => explain(explaining !== key));
    on('conn-cancel', 'click', () => explain(false));
    on('conn-go', 'click', () => connect(false));
    on('conn-off', 'click', () => {
      notices[key] = '';
      update('enabledServices', false);
    });
    on('conn-go-pick', 'click', () => connect(true));
    on('conn-pick', 'click', () => settle(key, () => window.usageApi.relocateCli(key, true)));
    on('conn-reset', 'click', () => settle(key, () => window.usageApi.relocateCli(key, false)));
    on('opt-auto-refresh', 'change', () => update('autoRefresh', own('opt-auto-refresh', key).checked));
    on('opt-interval', 'change', () => update('refreshIntervalSec', Number(own('opt-interval', key).value)));
  }

  /** Closes the question about the source. The keyboard goes on from where the question came from. */
  function endSwitch(source) {
    switchingTo = null;
    render();
    own('opt-source', 'claude').focus();
    if (source) window.usageApi.updateSettings({ claudeSource: source });
  }
  own('opt-source', 'claude').addEventListener('change', () => {
    const { settings } = currentState;
    const source = own('opt-source', 'claude').value;
    notices.claude = '';
    explaining = null;
    // Nothing ends with it unless one of them is connected.
    const isAsked = settings?.enabledServices?.claude === true;
    switchingTo = isAsked ? source : null;
    if (!isAsked) window.usageApi.updateSettings({ claudeSource: source });
    else render();
  });
  own('switch-cancel', 'claude').addEventListener('click', () => endSwitch(null));
  own('switch-go', 'claude').addEventListener('click', () => endSwitch(switchingTo));

  function updateWindowsVisibility(key, changedEl) {
    if (!optWin5h.checked && !optWinWeekly.checked) {
      // Keep at least one limit selected
      changedEl.checked = true;
      return;
    }
    window.usageApi.updateSettings({ showWindows: { [key]: changedEl.checked } });
  }
  optWin5h.addEventListener('change', () => updateWindowsVisibility('fiveHour', optWin5h));
  optWinWeekly.addEventListener('change', () => updateWindowsVisibility('weekly', optWinWeekly));

  window.addEventListener('keydown', (e) => {
    if (e.key === 'Escape') {
      if (!syncTipEl.classList.contains('hidden')) {
        showSyncTip(false);
      } else if (showingSettings) {
        setSettingsVisible(false);
      } else {
        window.usageApi.hidePopup();
      }
    }
  });

  const inbox = createStateInbox((payload) => {
    currentState = payload;
    render();
  });
  window.usageApi.onStateUpdate(inbox.event);
  inbox.answer(window.usageApi.getState());

  const checkWait = createWaitCheck(() => inbox.answer(window.usageApi.getState()).catch(() => {}));

  // Live 1-second tick for smooth countdown updates while popup is open
  setInterval(() => {
    if (!currentState.snapshot) return;
    checkWait(currentState, Date.now());
    if (showingSettings) syncRefreshButton(Date.now());
    else render();
  }, 1000);
})();
