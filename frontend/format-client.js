(function (root) {
  'use strict';

  // The one place that decides which services the screens draw and offer in the settings, and in
  // which order. A service without a line here is not mentioned anywhere.
  const SERVICES = [
    { key: 'claude', title: 'Claude', short: 'CL', cli: false },
    { key: 'codex', title: 'Codex', short: 'CX', cli: true },
    { key: 'antigravity', title: 'Antigravity', short: 'AG', cli: true },
  ];

  /** Whether the numbers of a service come from running its CLI. Claude has another way as well. */
  const usesCli = (key, settings) =>
    key === 'claude' ? settings?.claudeSource === 'cli' : SERVICES.some((service) => service.key === key && service.cli);
  const runsClaude = (key, settings) => key === 'claude' && usesCli(key, settings);

  function clampPercent(value) {
    if (typeof value !== 'number' || !Number.isFinite(value)) return null;
    return Math.max(0, Math.min(100, value));
  }

  /** For the screen only, never to decide anything. */
  const roundPercent = (value) => (value === null ? null : Math.round(value * 10) / 10);

  function formatCountdown(resetAtMs, nowMs = Date.now(), opts = {}) {
    if (!resetAtMs || !Number.isFinite(resetAtMs)) return '-';
    const diffMs = resetAtMs - nowMs;
    if (diffMs <= 0) return opts.compact ? '초기화' : '초기화됨';

    const totalSeconds = Math.ceil(diffMs / 1000);
    if (!opts.compact && totalSeconds < 60) {
      return `${totalSeconds}초 남음`;
    }

    const totalMinutes = Math.ceil(diffMs / 60000);
    const days = Math.floor(totalMinutes / (60 * 24));
    const hours = Math.floor((totalMinutes % (60 * 24)) / 60);
    const minutes = totalMinutes % 60;

    if (opts.compact) {
      if (days > 0) return hours > 0 ? `${days}일${hours}h` : `${days}일`;
      if (hours > 0) return minutes > 0 ? `${hours}h${minutes}m` : `${hours}h`;
      return `${minutes}m`;
    }

    if (days > 0) return hours > 0 ? `${days}일 ${hours}시간 남음` : `${days}일 남음`;
    if (hours > 0) return minutes > 0 ? `${hours}시간 ${minutes}분 남음` : `${hours}시간 남음`;
    return `${minutes}분 남음`;
  }

  function formatResetTime(resetAtMs, nowMs = Date.now()) {
    if (!resetAtMs || !Number.isFinite(resetAtMs)) return '-';
    const date = new Date(resetAtMs);
    const now = new Date(nowMs);
    const sameDay =
      date.getFullYear() === now.getFullYear() &&
      date.getMonth() === now.getMonth() &&
      date.getDate() === now.getDate();

    const tomorrow = new Date(now);
    tomorrow.setDate(now.getDate() + 1);
    const isTomorrow =
      date.getFullYear() === tomorrow.getFullYear() &&
      date.getMonth() === tomorrow.getMonth() &&
      date.getDate() === tomorrow.getDate();

    const hours = date.getHours();
    const minutes = String(date.getMinutes()).padStart(2, '0');
    const period = hours < 12 ? '오전' : '오후';
    const hour12 = hours % 12 === 0 ? 12 : hours % 12;
    const timeStr = `${period} ${hour12}:${minutes}`;

    if (sameDay) return `오늘 ${timeStr}`;
    if (isTomorrow) return `내일 ${timeStr}`;

    const weekdays = ['일', '월', '화', '수', '목', '금', '토'];
    return `${date.getMonth() + 1}/${date.getDate()}(${weekdays[date.getDay()]}) ${timeStr}`;
  }

  function formatUpdatedAgo(updatedAtMs, nowMs = Date.now()) {
    if (!updatedAtMs || updatedAtMs > nowMs) return '대기 중';
    const sec = Math.floor((nowMs - updatedAtMs) / 1000);
    if (sec < 10) return '방금 업데이트';
    if (sec < 60) return `${sec}초 전`;
    const min = Math.floor(sec / 60);
    if (min < 60) return `${min}분 전`;
    return `${Math.floor(min / 60)}시간 전`;
  }

  const two = (number) => String(number).padStart(2, '0');

  /** When the values of a service are from. Those of a status line are not asked for but received. */
  function formatObserved(key, settings, observedAtMs, nowMs = Date.now(), withAge = true) {
    if (!Number.isFinite(observedAtMs) || observedAtMs > nowMs) return '관측 없음';
    const at = new Date(observedAtMs);
    const date = `${at.getFullYear()}-${two(at.getMonth() + 1)}-${two(at.getDate())}`;
    const time = `${usesCli(key, settings) ? '최근 관측' : '최근 수신'} ${date} ${two(at.getHours())}:${two(at.getMinutes())}`;
    return withAge ? `${time} (${minutesSince(observedAtMs, nowMs)}분 전)` : time;
  }

  const minutesSince = (atMs, nowMs) => Math.floor((nowMs - atMs) / 60000);

  function formatWait(waitMs) {
    const seconds = Math.ceil(waitMs / 1000);
    return seconds < 60 ? `${seconds}초` : `${Math.floor(seconds / 60)}분 ${seconds % 60}초`;
  }

  // The same limits as in `models.rs`, for a page that stays open while they pass.
  const STATUS_LINE_FRESH_MS = 5 * 60000;
  const STALE_AFTER_MS = 15 * 60000;
  const HIDE_AFTER_MS = 60 * 60000;
  const LAST_WAITING_TEXT = 'Claude Code에서 새 값을 기다리는 중입니다.';
  const BY_ITSELF_TEXT = '뒤에 자동으로 갱신합니다.';
  const PRESS_SYNC_TEXT = '[지금 동기화]를 누르세요.';
  const LAST_MANUAL_TEXT = `자동 갱신이 꺼져 있습니다. ${PRESS_SYNC_TEXT}`;
  const lastText = (minutes) => `마지막 값 · ${minutes}분 전`;

  /**
   * How old the value of a window is, judged as in `models.rs`. A time that is not known or, for a
   * clock that was set back, in the future has no age and is not shown. What has ended keeps its
   * time: something was there.
   */
  function windowFreshness(key, settings, observedAtMs, resetAtMs, nowMs) {
    const ageMs = nowMs - observedAtMs;
    if (!Number.isFinite(observedAtMs) || observedAtMs < 0 || !(ageMs >= 0)) {
      return { state: 'hidden', ageMs: null, minutes: null, displayAtMs: null };
    }
    const hasReset = Number.isFinite(resetAtMs) && resetAtMs <= nowMs;
    const isStale = usesCli(key, settings) ? ageMs >= STALE_AFTER_MS : ageMs > STATUS_LINE_FRESH_MS;
    const state = hasReset || ageMs >= HIDE_AFTER_MS ? 'hidden' : isStale ? 'stale' : 'fresh';
    return { state, ageMs, minutes: minutesSince(observedAtMs, nowMs), displayAtMs: observedAtMs };
  }

  /** The same limit as in `tray_icon.rs`. Takes what is used as received, not the number on screen. */
  function getSeverity(usedPercent) {
    if (usedPercent === null || usedPercent === undefined || Number.isNaN(usedPercent)) return 'unknown';
    return usedPercent >= 90 ? 'danger' : 'ok';
  }

  /** How a limit is drawn. The gray of a last value goes before the red. */
  function windowLook(usedPercent, svc) {
    const severity = getSeverity(usedPercent);
    return severity !== 'unknown' && svc.lastMinutes !== null ? 'last' : severity;
  }

  function getDisplayPercent(usedPercent, mode = 'used') {
    const shown = roundPercent(clampPercent(usedPercent));
    if (shown === null) return null;
    return mode === 'remaining' ? roundPercent(100 - shown) : shown;
  }

  /** The number to write. Rounded once and from what was received: 89.45 is 89, although 89.5 is 90. */
  function wholePercent(usedPercent, mode = 'used') {
    const used = clampPercent(usedPercent);
    if (used === null) return null;
    return Math.round(mode === 'remaining' ? 100 - used : used);
  }

  function escapeHtml(str) {
    return String(str ?? '')
      .replace(/&/g, '&amp;')
      .replace(/</g, '&lt;')
      .replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;')
      .replace(/'/g, '&#39;');
  }

  // Codes come from the backend; a text from outside is never shown.
  const ERROR_TEXT = {
    missingCli: '도구를 찾을 수 없습니다',
    pathChanged: '설치 위치를 다시 확인하세요',
    environmentUnsupported: '지원하지 않는 환경입니다',
    unexpectedChild: '예상하지 못한 프로그램이 실행되어 중단했습니다',
    authRequired: '공식 도구에서 로그인 상태를 확인하세요',
    unsupported: '지원하지 않는 방식입니다',
    noData: '지원하는 한도 정보가 없습니다',
    invalidData: '받은 정보를 해석할 수 없습니다',
    timeout: '응답이 늦어 중단했습니다',
    cleanupDelayed: '이전 사용량 조회가 끝나지 않았습니다. 이전 조회가 끝난 것을 확인하고 다시 조회해주세요.',
    limited: '조회 제한 중입니다. 잠시 후 다시 시도하세요',
    unavailable: '잠시 후 다시 시도하세요',
    unsupportedResponse: '지원하지 않는 응답입니다. Claude 상태줄 방식을 이용하세요.',
    trafficRestricted: '비필수 통신 차단 설정으로 CLI 조회를 실행하지 않습니다.',
    limitsUnavailable: '한도 정보가 제공되지 않았습니다. Claude Code의 로그인과 사용 환경을 확인하세요.',
  };
  /** What there is to add to that for the CLI of Claude. */
  const CLAUDE_ERROR_HELP = {
    unsupported: '확인된 Claude Code 버전은 2.1.358입니다. 상태줄 방식을 이용하세요',
    unsupportedResponse: '계정 조건 때문에 응답에 한도 정보가 없을 수도 있습니다.',
  };
  /** What has to change on this PC before a CLI can be run. As in `tray_icon.rs`. */
  const OBSTACLES = ['missingCli', 'pathChanged', 'environmentUnsupported', 'unsupported', 'trafficRestricted'];

  const SYNC_TEXT = '지금 동기화';
  const RUNNING_TEXT = '동기화 중…';
  const DELAYED_TEXT = '이전 조회 종료 확인 중';
  const RESUME_TEXT = '지금 동기화를 눌러 조회를 시작하세요';
  const RESUME_CLI_TEXT = '지금 동기화로 조회를 재개하세요';
  const DISCOVER_TEXT = '지금 동기화로 설치 위치를 확인하세요';
  const NOT_CONNECTED_TEXT = '연결 안 됨';
  const HELD_TEXT = '예약 조회가 중단되었습니다. 지금 동기화하거나 다시 연결하세요';
  const STOPPED_TEXT = '예약 중단';
  const CLEARED_TEXT = `예약 조회가 중단되었습니다. ${PRESS_SYNC_TEXT}`;
  const RELOCATE_TEXT = '설정에서 [위치 재설정]을 누르세요.';
  const RECHECK_TEXT = '설정에서 [위치 재설정]을 눌러 다시 확인하세요.';
  const PICK_TEXT = '설정에서 [파일 선택]을 누르세요.';
  const CLAUDE_SYNC_TEXT = '받은 값만 다시 읽습니다. 새 한도는 Claude Code 상태줄에서 전달됩니다.';
  const NEVER_ASKED_TEXT = '아직 조회하지 않았습니다';
  const CHECK_SETTINGS_TEXT = '설정에서 연결을 확인하세요';
  const NO_RESET_TEXT = '리셋 시각 미제공';
  const WINDOWS = [
    ['fiveHour', '5시간'],
    ['weekly', '주간'],
  ];

  // In the order in which they are shown.
  const SAVE_WARNING_TEXT = {
    resumeSessionOnly: '이번 실행에서만 조회를 재개했습니다. 다시 실행하면 동기화가 필요합니다',
    switchSessionOnly: '저장하지 못해 끈 항목을 이번 실행에만 적용했습니다. 다시 실행하면 되돌아갈 수 있습니다',
    failed: '변경하거나 저장하지 못해 이전 상태를 유지합니다',
    autoRefreshStopSessionOnly:
      '이번 실행에서는 자동 갱신을 중단했습니다. 다시 실행하면 자동 갱신이 켜질 수 있습니다',
    claudeFileRemains: 'Claude 수치 파일을 지우지 못했습니다. 상태줄 명령이 계속 기록할 수 있습니다',
    cliChoiceRemains: '선택한 프로그램 위치를 지우지 못했습니다. 다시 연결할 때 위치를 새로 확인합니다',
  };

  /** Each known warning once. A code that is not known is left out, also when it is the only one. */
  function saveWarningLines(codes) {
    return Object.keys(SAVE_WARNING_TEXT)
      .filter((code) => codes?.includes(code))
      .map((code) => SAVE_WARNING_TEXT[code]);
  }

  function errorText(code) {
    return Object.hasOwn(ERROR_TEXT, code) ? ERROR_TEXT[code] : ERROR_TEXT.unavailable;
  }

  function visibleWindow(key, settings, win, observedAtMs, nowMs) {
    const usedPercent = clampPercent(win?.usedPercent);
    if (usedPercent === null) return null;
    const resetAtMs = Number.isFinite(win.resetAtMs) ? win.resetAtMs : null;
    // A window that has reset is unknown until the next answer, not 0%.
    const { state } = windowFreshness(key, settings, observedAtMs, resetAtMs, nowMs);
    return state === 'hidden' ? null : { usedPercent, resetAtMs };
  }

  // One description of a service for both the bar and the dashboard.
  function describeService(key, { settings, snapshot } = {}, nowMs = Date.now()) {
    const svc = snapshot?.services?.[key];
    // `lastMinutes` is there only for values that nothing has followed for a while.
    const base = { fiveHour: null, weekly: null, notice: '', observedAtMs: null, lastMinutes: null };
    if (settings?.enabledServices?.[key] !== true || svc?.status === 'disabled') {
      return { ...base, kind: 'disabled', label: NOT_CONNECTED_TEXT };
    }
    if (settings.resumeRequired) {
      const { byUser, isBlocked, isDelayed } = nextQuery(key, { settings, snapshot }, nowMs);
      // A sync would not help this one, so that is not what is needed.
      if (isBlocked || isDelayed) return { ...base, kind: 'error', label: '조회 오류', notice: obstacleText(svc) };
      const text = usesCli(key, settings) ? stepText(key, settings) : RESUME_TEXT;
      return { ...base, kind: 'hold', label: '동기화 필요', notice: byUser ? text : '' };
    }
    // Both windows are from the same moment, so they get old together. Each has its own end.
    const { state, minutes, displayAtMs } = windowFreshness(key, settings, svc?.observedAtMs, null, nowMs);
    const values = {
      ...base,
      fiveHour: visibleWindow(key, settings, svc?.fiveHour, svc?.observedAtMs, nowMs),
      weekly: visibleWindow(key, settings, svc?.weekly, svc?.observedAtMs, nowMs),
      observedAtMs: displayAtMs,
    };
    const hasValue = Boolean(values.fiveHour || values.weekly);
    if (hasValue && state === 'stale') values.lastMinutes = minutes;
    if (svc?.status === 'error') {
      const reason = errorText(svc.errorCode);
      const isPlain = !hasValue || values.lastMinutes !== null;
      return { ...values, kind: 'error', label: '조회 오류', notice: isPlain ? reason : `${reason} · 이전 값` };
    }
    if (values.lastMinutes !== null) return { ...values, kind: 'last', label: lastText(values.lastMinutes) };
    if (hasValue) return { ...values, kind: 'ok', label: '연결됨' };
    if (svc?.sync?.phase === 'running') return { ...values, kind: 'loading', label: RUNNING_TEXT };
    return { ...values, kind: 'idle', label: '대기' };
  }

  const isOn = (settings, key) => settings?.enabledServices?.[key] === true;

  /** The same choice as in the tray: connected and not hidden. */
  function shownServices(settings) {
    return SERVICES.filter(({ key }) => isOn(settings, key) && settings.showServices?.[key] !== false);
  }

  /** Why there is no service to show. */
  function emptyText(settings) {
    return SERVICES.some(({ key }) => isOn(settings, key)) ? '표시할 서비스 없음' : NOT_CONNECTED_TEXT;
  }

  /** The limits that the last good answer is known not to have. */
  function missingWindows(key, { settings, snapshot } = {}) {
    const svc = snapshot?.services?.[key];
    const source = usesCli(key, settings) ? '최근 정상 응답에' : '최근 상태줄 기록에';
    return WINDOWS.filter(([name]) => svc?.windowAvailability?.[name] === 'absent').map(([name, label]) => ({
      name,
      text: `${source} ${label} 한도가 없습니다`,
    }));
  }

  /**
   * How long a wait still takes. It is over when the app says so and not before: the clock may have
   * been set, and nobody must be told to ask while that would do nothing.
   */
  const waitLeft = (ends, nowMs) => (ends ? Math.max(1, ends - nowMs) : 0);

  /** Until when all hidden services together have to wait. */
  const hiddenWaitEnds = (snapshot) => (snapshot?.hiddenSync?.state === 'waitUntil' ? snapshot.hiddenSync.atMs : 0);

  /** Until when the user cannot sync this service. 0 if there is nothing to wait for. */
  const manualWaitEnds = (svc) => Number(svc?.sync?.manualAtMs) || 0;

  /**
   * Asks the app for its state when the time of a wait is up and it has not said so: its news may
   * have been lost. Once for each end, whatever becomes of the answer.
   */
  function createWaitCheck(ask) {
    const asked = {};
    return ({ settings, snapshot }, nowMs) => {
      const waits = shownServices(settings).map(({ key }) => [key, manualWaitEnds(snapshot?.services?.[key])]);
      const over = [...waits, ['hidden', hiddenWaitEnds(snapshot)]].filter(([name, ends]) => ends && ends <= nowMs && ends !== asked[name]);
      if (!over.length) return;
      Object.assign(asked, Object.fromEntries(over));
      ask();
    };
  }

  /** Whether a CLI cannot be run before something else is done. Of a hidden one it is only known that
   *  nothing hidden can be asked, or if there is no other hidden one. */
  function isCliBlocked(key, { settings, snapshot } = {}) {
    if (!isOn(settings, key) || !usesCli(key, settings)) return false;
    if (settings.cliSetup?.[key] === 'chooseRequired') return true;
    if (settings.showServices?.[key] !== false) return OBSTACLES.includes(snapshot?.services?.[key]?.errorCode);
    const others = SERVICES.some((other) => other.key !== key && isOn(settings, other.key) && settings.showServices?.[other.key] === false);
    return others || !snapshot?.hiddenSync;
  }

  /** Why that is so. Without a code the location was never chosen. */
  const obstacleText = (svc) => errorText(svc?.errorCode ?? 'missingCli');

  /** What to do about the location of a CLI that cannot be run. */
  function locationLines(key, { settings, snapshot }) {
    const setup = settings.cliSetup?.[key];
    if (setup === 'chooseRequired') return [PICK_TEXT];
    const code = snapshot?.services?.[key]?.errorCode;
    // There is no such button before the location is known.
    if (code === 'environmentUnsupported') return setup ? [] : [RECHECK_TEXT];
    return ['missingCli', 'pathChanged'].includes(code) ? [RELOCATE_TEXT] : [];
  }

  /** What a sync would do first for a CLI after damaged settings. */
  const stepText = (key, settings) => (settings.cliSetup?.[key] === 'discoverOnce' ? DISCOVER_TEXT : RESUME_CLI_TEXT);

  /** Whether a CLI refreshes itself. It is off unless it was turned on. */
  const refreshesItself = (key, settings) => settings?.autoRefresh?.[key] === true;

  /** Whether nothing has been asked of a CLI since it was connected or the app started. */
  function isUnasked(key, { settings, snapshot } = {}) {
    const svc = snapshot?.services?.[key];
    if (!svc || !isOn(settings, key) || !usesCli(key, settings) || settings.resumeRequired) return false;
    return !Number.isFinite(svc.sync?.completedAtMs) && !Number.isFinite(svc.observedAtMs) && !svc.errorCode;
  }

  /**
   * The one place that decides whether a connected service can be asked: by the user now, and by
   * itself later. All that is said about its next query follows from this, so that nobody is told
   * to do, or to wait for, what would do nothing.
   */
  function nextQuery(key, { settings, snapshot } = {}, nowMs = Date.now()) {
    const svc = snapshot?.services?.[key];
    // Of a hidden service only what is known of all the hidden ones together.
    const hidden = svc ? null : snapshot?.hiddenSync;
    const isCli = usesCli(key, settings);
    const isBlocked = isCliBlocked(key, { settings, snapshot });
    const setup = settings?.cliSetup?.[key];
    const isReady = settings?.settingsState === 'ready';
    const mustResume = settings?.resumeRequired === true;
    const isRunning = svc?.sync?.phase === 'running' || hidden?.state === 'running';
    // Its last run still has not ended, and nobody knows when it will.
    const isDelayed = svc?.sync?.phase === 'cleanupDelayed';
    const waitMs = waitLeft(hidden ? hiddenWaitEnds(snapshot) : manualWaitEnds(svc), nowMs);
    const isManual = isCli && !refreshesItself(key, settings);
    // What is off cannot have stopped.
    const isHeld = isCli && settings?.retryRequiresUser?.[key] === true && !isManual;
    // Without a known location nothing is asked by itself. A status line is looked at all the time.
    const dueAtMs = Number(svc?.sync?.retryAtMs) || 0;
    const isPlanned = !isCli || !svc || (dueAtMs > 0 && !isRunning);
    const byItself = isReady && !mustResume && !isHeld && !isManual && !setup && !isBlocked && !isDelayed && isPlanned;
    return {
      isRunning,
      isDelayed,
      waitMs,
      // Until it is asked by itself. During a limit only the end of that is told.
      dueMs: isCli && byItself && svc?.errorCode !== 'limited' ? waitLeft(dueAtMs, nowMs) : 0,
      isHeld,
      // What had stopped it is gone, and it has not been asked since.
      isCleared: svc?.sync?.phase === 'cleared',
      isManual,
      isBlocked,
      byUser: isReady && !isRunning && !isDelayed && !isBlocked && waitMs === 0,
      byItself,
    };
  }

  /** That the schedule has stopped, and what to do about it if that can be done now. */
  const heldText = ({ isHeld, isCleared, byUser }) => {
    if (!isHeld) return '';
    if (!byUser) return STOPPED_TEXT;
    return isCleared ? CLEARED_TEXT : HELD_TEXT;
  };

  /** Every name in SERVICES is read with a vowel at its end, so "는" is right for all of them. The
   *  hidden ones have no name here. */
  const waitText = (title, waitMs) => `${title ? `${title}는 ` : ''}${formatWait(waitMs)} 뒤에 다시 조회할 수 있습니다.`;
  const dueText = (title, dueMs) => `${title}는 ${formatWait(dueMs)} ${BY_ITSELF_TEXT}`;

  /** If both come at the same time, there will be nothing left to do for the user. */
  const isDueFirst = ({ waitMs, dueMs }) => dueMs > 0 && dueMs === waitMs;
  const waitOrDueText = (title, next) => (isDueFirst(next) ? dueText(title, next.dueMs) : waitText(title, next.waitMs));

  /**
   * What "sync now" could do for all connected services together: whether there is any that it would
   * ask, whether any is being asked, and all of that in words.
   */
  function syncChoice({ settings, snapshot } = {}, nowMs = Date.now()) {
    if (!SERVICES.some(({ key }) => isOn(settings, key))) return { possible: false, running: false, none: true, text: `${SYNC_TEXT} · 연결 안 됨` };
    let [possible, running] = [false, false];
    const waits = [];
    const obstacles = [];
    for (const { key, title } of shownServices(settings)) {
      const next = nextQuery(key, { settings, snapshot }, nowMs);
      const svc = snapshot?.services?.[key];
      if (next.isRunning) running = true;
      else if (next.isDelayed) obstacles.push(`${title}: ${DELAYED_TEXT}`);
      else if (next.isBlocked) obstacles.push(`${title}: ${obstacleText(svc)}`);
      else if (next.waitMs > 0) waits.push({ ...next, title });
      else if (next.byUser) possible = true;
    }
    // All that is known of the hidden ones, and of all of them together.
    const hidden = snapshot?.hiddenSync;
    const hiddenMs = waitLeft(hiddenWaitEnds(snapshot), nowMs);
    if (hidden?.state === 'running') running = true;
    else if (hiddenMs > 0) waits.push({ waitMs: hiddenMs });
    else if (hidden) possible = true;
    if (running) return { possible, running, none: false, text: RUNNING_TEXT };
    // Each that has to wait. Of the hidden ones only when they are the first to be free.
    waits.sort((a, b) => a.waitMs - b.waitMs);
    const told = waits.filter(({ title }, i) => title || (!possible && i === 0));
    const lines = told.map((wait) => waitOrDueText(wait.title, wait));
    lines.push(...obstacles);
    // Nothing can be asked, and what is in the way belongs to a hidden service.
    if (!possible && !lines.length) lines.push(CHECK_SETTINGS_TEXT);
    return { possible, running, none: false, text: [SYNC_TEXT, ...lines].join('\n') };
  }

  const CLAUDE_README = "README.md의 ‘Claude 상태줄 등록과 되돌리기’";
  const CLAUDE_GUIDE = {
    connect: `상태줄 방식으로 Claude 사용량을 보려면 연결 후 Claude Code에 상태줄 명령을 등록해야 합니다. ${CLAUDE_README}를 확인하세요.`,
    waitingTitle: 'Claude 한도 정보를 기다리고 있습니다',
    waiting: `Claude Code 상태줄 등록이 필요합니다. 이미 등록했다면 Claude Code에서 응답을 받은 뒤 다시 확인하세요. ${CLAUDE_README}를 참고하세요.`,
    connected: `Claude 상태줄 등록과 해제 방법은 ${CLAUDE_README}에 있습니다.`,
    disconnect: `먼저 ${CLAUDE_README}에 따라 원래 상태줄로 되돌린 뒤 연결을 끄세요.`,
  };

  /** Whether nothing was ever received since Claude was connected. False if that is not known: before
   *  the file has been read, after an error, or if the file has values that cannot be shown. */
  function awaitsFirstLimits({ settings, snapshot } = {}) {
    const svc = snapshot?.services?.claude;
    // While the settings keep everything off, it waits for nothing.
    if (!isOn(settings, 'claude') || usesCli('claude', settings) || settings.settingsState !== 'ready' || settings.resumeRequired || !svc) return false;
    const wasRead = Number.isFinite(svc.sync?.completedAtMs) && ['idle', 'loading'].includes(svc.status);
    const received = Number.isFinite(svc.observedAtMs) || WINDOWS.some(([name]) => svc.windowAvailability?.[name] === 'present');
    return wasRead && !received;
  }

  /** Whether the user is told that nothing was asked yet: only if that is all there is to say, and
   *  only while a sync would ask it. The same rule as in `tray_icon.rs`. */
  function isAwaitingFirst(key, state, nowMs = Date.now()) {
    const { isManual, byUser } = nextQuery(key, state, nowMs);
    return isManual && byUser && isUnasked(key, state) && !state.settings.cliSetup?.[key];
  }
  const FIRST_LINES = [NEVER_ASKED_TEXT, PRESS_SYNC_TEXT];
  const FIRST_TEXT = `${NEVER_ASKED_TEXT}. ${PRESS_SYNC_TEXT}`;

  /** What comes next: what can be done about it now, or when it is asked by itself. `kind` is that of
   *  `describeService`. */
  function scheduleLines(key, title, state, next, kind, nowMs) {
    const { settings, snapshot } = state;
    const { isRunning, isHeld, isManual, isBlocked, waitMs, dueMs, byUser, byItself } = next;
    if (!usesCli(key, settings)) return byItself && !isRunning && kind === 'last' ? [LAST_WAITING_TEXT] : [];
    if (isRunning) return [];
    if (isHeld) {
      // Codex may have been limited, and says when it can be asked instead.
      const svc = snapshot?.services?.[key];
      const mayBeLimited = key === 'codex' && svc?.sync?.phase === 'failed' && svc.errorCode === 'unavailable';
      return [mayBeLimited ? STOPPED_TEXT : heldText(next)];
    }
    if (isBlocked || settings.settingsState !== 'ready') return [];
    if (settings.cliSetup?.[key] === 'discoverOnce') return byUser ? [DISCOVER_TEXT] : [];
    if (isAwaitingFirst(key, state, nowMs)) return FIRST_LINES;
    if (isManual) return byUser ? [LAST_MANUAL_TEXT] : [];
    // The wait has told it already, or is all that is told next to a last value.
    return dueMs === 0 || isDueFirst(next) || (waitMs > 0 && kind === 'last') ? [] : [dueText(title, dueMs)];
  }

  /** Whether a line of `serviceLines` is about the last value itself. */
  const isLastLine = (line, { lastMinutes }) =>
    lastMinutes !== null && ([lastText(lastMinutes), LAST_WAITING_TEXT, LAST_MANUAL_TEXT].includes(line) || line.endsWith(BY_ITSELF_TEXT));

  /** What else there is to say about a connected service, from the most to the least urgent. */
  function serviceLines(key, state, nowMs = Date.now()) {
    const { settings, snapshot } = state;
    const svc = snapshot?.services?.[key];
    const { phase, completedAtMs } = svc?.sync ?? {};
    const lines = [];
    const isCli = usesCli(key, settings);
    const { title } = SERVICES.find((service) => service.key === key);
    const next = nextQuery(key, state, nowMs);
    if (settings?.resumeRequired) {
      if (next.isBlocked) return locationLines(key, state);
      return isCli && next.byUser ? [stepText(key, settings)] : lines;
    }
    const { lastMinutes, kind, observedAtMs } = describeService(key, state, nowMs);
    if (next.isRunning) lines.push(RUNNING_TEXT);
    else if (next.waitMs > 0 && !next.isBlocked) lines.push(waitOrDueText(title, next));
    if (next.isBlocked && !next.isRunning) lines.push(...locationLines(key, state));
    if (runsClaude(key, settings) && Object.hasOwn(CLAUDE_ERROR_HELP, svc?.errorCode)) lines.push(CLAUDE_ERROR_HELP[svc.errorCode]);
    if (kind === 'error' && lastMinutes !== null) {
      lines.unshift(lastText(lastMinutes));
    } else if (kind !== 'last') {
      // Of a last value, what it waits for says more than what the last request has found.
      const sinceDone = nowMs - completedAtMs;
      const isNew = observedAtMs !== null && sinceDone >= 0 && sinceDone < 5000;
      if (key === 'claude' && awaitsFirstLimits(state)) lines.push(CLAUDE_SYNC_TEXT);
      if (isNew && (phase === 'updated' || (isCli && phase === 'unchanged'))) lines.push('방금 갱신됨');
      else if (!isCli && phase === 'unchanged' && observedAtMs !== null) lines.push('새로 받은 값 없음', CLAUDE_SYNC_TEXT);
    }
    lines.push(...scheduleLines(key, title, state, next, kind, nowMs));
    const { fiveHour, weekly } = settings?.showWindows ?? {};
    const shows = (name) => (fiveHour === false && weekly === false) || settings?.showWindows?.[name] !== false;
    lines.push(...missingWindows(key, state).filter(({ name }) => shows(name)).map(({ text }) => text));
    return lines;
  }

  // Answers can overtake each other. What arrived as an event, or as the answer to a later
  // request, is newer than the answer to a request made before it.
  function createStateInbox(show) {
    let events = 0;
    let requests = 0;
    let shown = 0;
    return {
      event(payload) {
        events += 1;
        show(payload);
      },
      async answer(request) {
        const eventsBefore = events;
        const turn = (requests += 1);
        const payload = await request;
        if (events !== eventsBefore || turn < shown) return;
        shown = turn;
        show(payload);
      },
    };
  }

  // --- Look ---

  /** Marks the page with the look that the app has decided on. The colors are in theme.css. */
  function applyLook(taskbar, look) {
    const { dataset } = document.documentElement;
    dataset.theme = look || 'dark';
    dataset.barSurface = taskbar?.barSurface || 'transparent';
  }

  const LOGOS = 'service-logos';
  /**
   * Which symbol goes on a light and on a dark ground, and the darkest and lightest part of it.
   * Half of the official OpenAI picture is empty space, so all of it is drawn larger; nothing is cut.
   */
  const SYMBOLS = {
    claude: { light: 'claude.png', dark: 'claude.png', luminance: [0.286, 0.286] },
    codex: { light: 'openai-black.png', dark: 'openai-white.png', scale: 1.8 },
    antigravity: { light: 'antigravity.png', dark: 'antigravity.png', luminance: [0.256, 0.421] },
  };

  /** Relative luminance as in WCAG 2.2. Null for a color that is not opaque or not known. */
  function luminanceOf(color) {
    const [red, green, blue, alpha = 1] = String(color).match(/[\d.]+/g)?.map(Number) ?? [];
    if (!/^rgba?\(/.test(color) || blue === undefined || alpha < 1) return null;
    const linear = (part) => {
      const share = part / 255;
      return share <= 0.04045 ? share / 12.92 : ((share + 0.055) / 1.055) ** 2.4;
    };
    return 0.2126 * linear(red) + 0.7152 * linear(green) + 0.0722 * linear(blue);
  }

  /** The file for what is right behind the symbol, or null if it could not be told from it. */
  function symbolFor(key, look, groundColor) {
    const symbol = SYMBOLS[key];
    if (look !== 'highContrast') return symbol[look === 'light' ? 'light' : 'dark'];
    const ground = luminanceOf(groundColor);
    if (ground === null) return null;
    const contrast = (part) => (Math.max(part, ground) + 0.05) / (Math.min(part, ground) + 0.05);
    const isLight = contrast(0) > contrast(1);
    const parts = symbol.luminance ?? [isLight ? 0 : 1];
    return Math.min(...parts.map(contrast)) >= 3 ? symbol[isLight ? 'light' : 'dark'] : null;
  }

  /** What has become of each file. Each is asked for once, and only if it is needed. */
  const files = {};

  /**
   * The symbol of a service, or its short name while the file is not there. `changed` is called
   * when a file has arrived.
   */
  function renderServiceMark({ key, short }, size, { look, ground }, changed) {
    const file = symbolFor(key, look, ground);
    if (file && !files[file]) {
      files[file] = 'asked';
      const image = new Image();
      image.addEventListener('load', () => {
        files[file] = 'loaded';
        changed();
      });
      image.addEventListener('error', () => (files[file] = 'missing'));
      image.src = `${LOGOS}/${file}`;
    }
    if (!file || files[file] !== 'loaded') return `<span class="svc-abbr">${short}</span>`;
    const beyond = Math.round((size * ((SYMBOLS[key].scale ?? 1) - 1)) / 2);
    const side = size + 2 * beyond;
    return `<img class="svc-logo-img" src="${LOGOS}/${file}" width="${side}" height="${side}" style="margin:-${beyond}px" alt="" draggable="false">`;
  }

  root.UsageFormat = {
    SERVICES,
    WINDOWS,
    usesCli,
    nextQuery,
    heldText,
    isUnasked,
    isAwaitingFirst,
    FIRST_TEXT,
    refreshesItself,
    NO_RESET_TEXT,
    formatObserved,
    formatWait,
    windowFreshness,
    isLastLine,
    lastText,
    windowLook,
    saveWarningLines,
    errorText,
    emptyText,
    missingWindows,
    syncChoice,
    serviceLines,
    CLAUDE_GUIDE,
    awaitsFirstLimits,
    clampPercent,
    formatCountdown,
    formatResetTime,
    formatUpdatedAgo,
    getSeverity,
    getDisplayPercent,
    wholePercent,
    escapeHtml,
    RESUME_TEXT,
    describeService,
    shownServices,
    createStateInbox,
    createWaitCheck,
    applyLook,
    symbolFor,
    renderServiceMark,
  };
})(window);
