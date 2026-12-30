// Runs the real frontend scripts against a minimal page. Needs Node only: node --test tests/ui.test.mjs
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { existsSync, readdirSync, readFileSync } from 'node:fs';
import test from 'node:test';
import vm from 'node:vm';

const read = (path) => readFileSync(new URL(path, import.meta.url), 'utf8');
const NOW = 1893456000000;
const MINUTE = 60_000;
const KEYS = ['claude', 'codex', 'antigravity'];
/** What a service waits for, without the time. */
const AGAIN = '뒤에 다시 조회할 수 있습니다.';
const BEGINS = '뒤에 자동으로 갱신합니다.';
const fixture = JSON.parse(read('fixtures/weekly-only.json'));
const messages = JSON.parse(read('fixtures/messages.json'));
const flags = (on) => Object.fromEntries(KEYS.map((key) => [key, on]));

function element() {
  const classes = new Set();
  const listeners = {};
  const attributes = {};
  return {
    innerHTML: '',
    textContent: '',
    dataset: {},
    style: { setProperty() {}, removeProperty() {} },
    classList: {
      add: (name) => classes.add(name),
      remove: (name) => classes.delete(name),
      toggle: (name, on) => (on ? classes.add(name) : classes.delete(name)),
      contains: (name) => classes.has(name),
    },
    addEventListener: (type, run) => (listeners[type] = run),
    fire: (type, event = {}) => listeners[type](event),
    focus() {},
    setAttribute: (name, value) => (attributes[name] = value),
    getAttribute: (name) => attributes[name] ?? null,
    matches: () => true,
    querySelectorAll: () => [],
    getBoundingClientRect: () => ({ width: 100, height: 48 }),
  };
}

const blocked = (button) => button.getAttribute('aria-disabled') === 'true';
const settled = () => new Promise(setImmediate);

/** Loads bar.js or popup.js. `api` replaces parts of the app behind the page. */
async function load(page, api, now = NOW, format = read('../frontend/format-client.js'), ground = '') {
  const elements = {};
  const app = { sent: [], event: null, images: [], root: element(), on: {}, now, ticks: [] };
  const window = {
    addEventListener: (type, run) => (app.on[type] = run),
    usageApi: {
      onStateUpdate: (show) => (app.event = show),
      updateSettings: async (patch) => void app.sent.push(patch),
      resizeBar() {},
      resizePopup() {},
      ...api,
    },
  };
  class FixedDate extends Date {
    static now() {
      return app.now;
    }
  }
  class FakeImage {
    constructor() {
      app.images.push(this);
      this.on = {};
    }
    addEventListener(type, run) {
      this.on[type] = run;
    }
  }
  const context = vm.createContext({
    window,
    document: {
      getElementById: (id) => (elements[id] ??= element()),
      documentElement: app.root,
    },
    Image: FakeImage,
    getComputedStyle: () => ({ backgroundColor: ground }),
    ResizeObserver: class {
      observe() {}
    },
    requestAnimationFrame: (run) => run(),
    setInterval: (run, ms) => app.ticks.push({ run, ms }),
    Date: FixedDate,
  });
  for (const script of [format, read(`../frontend/${page}.js`)]) vm.runInContext(script, context);
  await settled();
  app.elements = elements;
  app.window = window;
  // What the settings say about every service is the same whatever is connected or hidden.
  const fixed = /^(connection-rows|tray-rows|service-chips|conn-|tray-note-)/;
  app.html = () =>
    Object.entries(elements)
      .filter(([id]) => !fixed.test(id))
      .map(([, e]) => `${e.innerHTML}\n${e.textContent}`)
      .join('\n');
  return app;
}

/** Everything a page wrote for `payload`. */
const render = async (page, payload, now) => (await load(page, { getState: async () => payload }, now)).html();

/** An answer of the app that comes when the test says so. */
function later() {
  const answer = {};
  answer.promise = new Promise((resolve) => (answer.come = (value) => (resolve(value), settled())));
  return answer;
}

const both = async (payload, now) => [await render('bar', payload, now), await render('popup', payload, now)];

function payload({ services = {}, ...settings } = {}) {
  return {
    settings: {
      displayMode: 'used',
      enabledServices: flags(true),
      showServices: flags(true),
      showWindows: { fiveHour: true, weekly: true },
      settingsState: 'ready',
      resumeRequired: false,
      runState: 'off',
      saveWarning: [],
      ...settings,
    },
    taskbar: { sizeMode: 'default', barHeight: 48 },
    snapshot: { updatedAtMs: NOW, services },
  };
}

const service = (changes = {}) => ({
  status: 'ok',
  errorCode: null,
  sync: { phase: 'updated', completedAtMs: NOW, retryAtMs: null },
  observedAtMs: NOW,
  fiveHour: { usedPercent: 0, resetAtMs: NOW + 60 * MINUTE },
  weekly: { usedPercent: 100, resetAtMs: NOW + 1440 * MINUTE },
  ...changes,
});
const only = (changes) => payload({ enabledServices: { claude: true }, services: { claude: service(changes) } });
const onlyOf = (key, svc) => payload({ enabledServices: { [key]: true }, services: { [key]: svc } });
const onlyCodex = (changes) => payload({ enabledServices: { codex: true }, services: { codex: service(changes) } });
const count = (text, part) => text.split(part).length - 1;

test('without any connection the screens say so and lead to the settings', async () => {
  const none = payload({ enabledServices: flags(false) });
  for (const html of await both(none)) {
    assert.ok(html.includes(`${messages.notConnected}<`));
    assert.doesNotMatch(html, /오류|%<|로그인|Claude|Codex|Antigravity|표시할 서비스 없음/);
  }
  const app = await load('popup', { getState: async () => none });
  assert.match(app.elements['dashboard-view'].innerHTML, /data-open-settings>서비스 연결</);
  assert.equal(blocked(app.elements['btn-refresh']), true);
  app.elements['dashboard-view'].fire('click', { target: { closest: () => ({}) } });
  assert.equal(app.elements['settings-view'].classList.contains('hidden'), false);
  // Once something is connected, the others are not mentioned.
  for (const html of await both(only())) assert.doesNotMatch(html, /Codex|Antigravity|연결 안 됨/);
});

test('connected without a value after recovery asks for a sync instead of looking broken', async () => {
  const idle = service({ status: 'idle', fiveHour: null, weekly: null, observedAtMs: null });
  for (const key of KEYS) {
    const state = payload({ enabledServices: { [key]: true }, resumeRequired: true, services: { [key]: idle } });
    for (const html of await both(state)) {
      assert.equal(count(html, key === 'claude' ? messages.resume : '지금 동기화로 조회를 재개하세요'), 1);
      assert.match(html, /동기화 필요/);
      assert.doesNotMatch(html, /오류|아직 조회하지/);
    }
    state.settings.resumeRequired = false;
    for (const html of await both(state)) assert.doesNotMatch(html, /눌러 조회를 시작하세요|조회를 재개하세요|동기화 필요/);
  }
});

test('weekly only is normal and the other window is a dash', async () => {
  const state = { ...payload({ enabledServices: { codex: true }, showServices: { claude: false, antigravity: false } }) };
  state.snapshot = fixture;
  const [bar, popup] = await both(state);
  assert.match(bar, /title="Codex \| 5시간: — \| 주간: 25% \(1일 후 초기화\) \| 최근 정상 응답에 5시간 한도가 없습니다 \| 최근 관측 /);
  assert.match(popup, /<li>최근 정상 응답에 5시간 한도가 없습니다</);
  assert.match(popup, /연결됨/);
  assert.match(popup, /window-pct unknown">—</);
  assert.match(popup, /window-pct ok">25%</);
  assert.doesNotMatch(bar + popup, /오류|>0%</);
});

test('0% and 100% are values, null is not', async () => {
  const [bar, popup] = await both(only());
  assert.match(bar, /5시간: 0%.*주간: 100%/);
  assert.match(popup, />0%<[\s\S]*>100%</);
  for (const html of await both(only({ status: 'idle', fiveHour: null, weekly: null }))) {
    assert.match(html, /대기/);
    assert.doesNotMatch(html, /%</);
  }
});

test('every service is drawn the same way', async () => {
  const views = [];
  const off = `<li>${ASK}</li>`;
  for (const key of KEYS) {
    const [bar, popup] = await both(payload({ enabledServices: { [key]: true }, services: { [key]: service() } }));
    assert.equal(count(popup, off), key === 'claude' ? 0 : 1);
    const own = (html, tag) => html.split(tag).find((part) => part.includes('100%'));
    const name = { claude: 'Claude', codex: 'Codex', antigravity: 'Antigravity' }[key];
    const same = (html) => html.replace('<li>그룹 중 최대 사용률</li>', '').replace(off, '').replaceAll(key, 'KEY').replaceAll(name, 'NAME').replace('최근 수신', '최근 관측').replace(/svc-abbr">../, 'svc-abbr">');
    views.push([same(own(bar, 'class="svc-seg')), same(own(popup, '<article'))].map((s) => s.trimEnd().split('</article>')[0]));
  }
  assert.deepEqual(views[1][1], views[0][1]);
  assert.deepEqual(views[2][1], views[0][1]);
  for (const [bar] of views) assert.match(bar, /title="NAME \| 5시간: 0% \(1h 후 초기화\) \| 주간: 100% \(1일 후 초기화\) \| 최근 관측 [-\d]+ [:\d]+ \(0분 전\)"/);
});

test('old values are marked and a window that has reset disappears', async () => {
  // Not what the app has called it, but its age.
  for (const html of await both(onlyCodex({ status: 'stale' }))) assert.doesNotMatch(html, /마지막 값|\blast\b/);
  for (const html of await both(onlyCodex(), NOW + 15 * MINUTE)) assert.match(html, /마지막 값 · 15분 전/);
  for (const html of await both(only({ status: 'error', errorCode: 'timeout' }))) {
    assert.match(html, /응답이 늦어 중단했습니다 · 이전 값/);
  }
  const [, popup] = await both(onlyCodex({ observedAtMs: NOW + 50 * MINUTE }), NOW + 60 * MINUTE);
  assert.doesNotMatch(popup, />0%</);
  assert.match(popup, />100%</);
});

test('each error code has its own fixed text', async () => {
  for (const [errorCode, text] of Object.entries(messages.errors)) {
    const [bar, popup] = await both(only({ status: 'error', errorCode, fiveHour: null, weekly: null }));
    assert.equal(popup.match(/notice-box error">([^<]+)</)[1], text);
    assert.equal(bar.match(/title="Claude: ([^"|]+) \| 최근 수신/)[1], text);
  }
  assert.equal(Object.keys(messages.errors).length, 15);
});

test('settings warnings are shown together', async () => {
  const html = await render('popup', payload({ settingsState: 'unreadable', runState: 'conflict', saveWarning: ['failed'] }));
  for (const text of [/읽을 수 없습니다/, /현재 위치와 다르게 등록/, /이전 상태를 유지합니다/]) assert.match(html, text);
});

const WARNINGS = {
  resumeSessionOnly: '이번 실행에서만 조회를 재개했습니다. 다시 실행하면 동기화가 필요합니다',
  switchSessionOnly: '저장하지 못해 끈 항목을 이번 실행에만 적용했습니다. 다시 실행하면 되돌아갈 수 있습니다',
  failed: '변경하거나 저장하지 못해 이전 상태를 유지합니다',
  autoRefreshStopSessionOnly: '이번 실행에서는 자동 갱신을 중단했습니다. 다시 실행하면 자동 갱신이 켜질 수 있습니다',
  claudeFileRemains: 'Claude 수치 파일을 지우지 못했습니다. 상태줄 명령이 계속 기록할 수 있습니다',
  cliChoiceRemains: '선택한 프로그램 위치를 지우지 못했습니다. 다시 연결할 때 위치를 새로 확인합니다',
};

test('every combination of save warnings is shown, one line each', async () => {
  const codes = Object.keys(WARNINGS);
  for (let bits = 0; bits < 2 ** codes.length; bits += 1) {
    const saveWarning = codes.filter((_, i) => bits & (1 << i));
    const app = await load('popup', { getState: async () => payload({ saveWarning }) });
    const lines = app.elements['settings-notice'].textContent.split('\n').filter(Boolean);
    assert.deepEqual(lines, saveWarning.map((code) => WARNINGS[code]));
  }
});

test('save warnings that are unknown, repeated or out of order do no harm', async () => {
  const saveWarning = ['failed', 'newer', 'constructor', null, 'resumeSessionOnly', 'failed'];
  const app = await load('popup', { getState: async () => payload({ saveWarning }) });
  assert.equal(app.elements['settings-notice'].textContent, `${WARNINGS.resumeSessionOnly}\n${WARNINGS.failed}`);
});

test('a switch sends what was changed and nothing else', async () => {
  // This page has not heard yet that Claude and the weekly limit were hidden elsewhere.
  const app = await load('popup', { getState: async () => payload({ barVisible: true, barAgentStyle: 'auto' }) });
  const use = (id, changes) => {
    Object.assign(app.elements[id], changes);
    app.elements[id].fire('change');
    return JSON.parse(JSON.stringify(app.sent.pop()));
  };
  const off = { checked: false };
  assert.deepEqual(use('opt-svc-claude', off), { showServices: { claude: false } });
  assert.deepEqual(use('opt-svc-codex', off), { showServices: { codex: false } });
  assert.deepEqual(use('opt-svc-antigravity', off), { showServices: { antigravity: false } });
  assert.deepEqual(use('opt-win-5h', off), { showWindows: { fiveHour: false } });
  assert.deepEqual(use('opt-win-5h', { checked: true }), { showWindows: { fiveHour: true } });
  assert.deepEqual(use('opt-win-weekly', off), { showWindows: { weekly: false } });
  assert.deepEqual(use('opt-bar-visible', off), { barVisible: false });
  assert.deepEqual(use('opt-bar-locked', { checked: true }), { barLocked: true });
  assert.deepEqual(use('opt-bar-compact', { checked: true }), { barCompact: true });
  assert.deepEqual(use('opt-bar-progress', off), { barShowProgress: false });
  assert.deepEqual(use('opt-bar-transparent', { checked: true }), { transparentMiniBar: true });
  assert.deepEqual(use('opt-display-mode', { value: 'remaining' }), { displayMode: 'remaining' });
  assert.deepEqual(use('opt-agent-style', { value: 'name' }), { barAgentStyle: 'name' });
  assert.deepEqual(use('opt-theme', { value: 'light' }), { theme: 'light' });
  assert.deepEqual(use('opt-interval-codex', { value: '600' }), { refreshIntervalSec: { codex: 600 } });
  assert.deepEqual(use('opt-interval-antigravity', { value: '60' }), { refreshIntervalSec: { antigravity: 60 } });
  assert.deepEqual(use('opt-auto-refresh-codex', off), { autoRefresh: { codex: false } });
  assert.deepEqual(use('opt-tray-claude', { value: 'weekly' }), { trayWindowByService: { claude: 'weekly' } });
  assert.deepEqual(use('opt-auto-launch', { checked: true }), { autoLaunch: true });
  // The last limit cannot be turned off: nothing is sent.
  Object.assign(app.elements['opt-win-5h'], off);
  app.elements['opt-win-5h'].fire('change');
  assert.deepEqual([app.sent.length, app.elements['opt-win-5h'].checked], [0, true]);
});

const ALL = Object.fromEntries(KEYS.map((key) => [key, service()]));
const before = () => payload({ services: ALL });
const hidden = () => {
  const { codex, ...services } = ALL;
  return payload({ services, showServices: { ...flags(true), codex: false } });
};

test('a state asked for before a change does not undo it', async () => {
  for (const page of ['bar', 'popup']) {
    const first = later();
    const app = await load(page, { getState: () => first.promise });
    app.event(hidden());
    assert.doesNotMatch(app.html(), /Codex/);
    await first.come(before());
    assert.match(app.html(), /Claude/);
    assert.doesNotMatch(app.html(), /Codex/, page);
  }
});

test('a service hidden while the settings are open leaves the page at once', async () => {
  const app = await load('popup', { getState: async () => before() });
  app.elements['btn-settings'].fire('click');
  assert.match(app.html(), /Codex/);
  app.event(hidden());
  assert.match(app.html(), /Claude/);
  assert.doesNotMatch(app.html(), /Codex/);
  app.event(payload({ services: ALL, showServices: flags(false) }));
  assert.doesNotMatch(app.html(), /Claude|Codex|Antigravity|%</);
});

test('a late answer to a sync does not undo a change', async () => {
  const answers = [later(), later(), later()];
  let asked = 0;
  const app = await load('popup', { getState: async () => before(), refresh: () => answers[asked++].promise });
  const button = app.elements['btn-refresh'];
  const pressed = button.fire('click');
  app.event(hidden());
  await answers[0].come(before());
  await pressed;
  assert.doesNotMatch(app.html(), /Codex/);
  assert.equal(button.classList.contains('spinning'), false);

  // Two answers in the wrong order, no event in between: the later request wins.
  button.fire('click');
  button.fire('click');
  await answers[2].come(hidden());
  await answers[1].come(before());
  assert.doesNotMatch(app.html(), /Codex/);
});

test('the answer to a changed setting is not drawn over a newer state', async () => {
  const answer = later();
  const app = await load('popup', { getState: async () => before(), updateSettings: () => answer.promise });
  app.elements['opt-bar-locked'].fire('change');
  app.event(hidden());
  await answer.come(before());
  assert.doesNotMatch(app.html(), /Codex/);
});

test('the first state is asked for once changes are heard', async () => {
  const listening = later();
  const calls = [];
  const window = {
    __TAURI__: {
      core: { invoke: async (name) => void calls.push(name) },
      event: { listen: () => listening.promise },
    },
  };
  vm.runInContext(read('../frontend/tauri-bridge.js'), vm.createContext({ window }));
  window.usageApi.onStateUpdate(() => {});
  window.usageApi.getState();
  await settled();
  assert.deepEqual(calls, []);
  await listening.come(() => {});
  assert.deepEqual(calls, ['get_state']);
});

test('hidden services are not drawn, and all hidden says so', async () => {
  const services = Object.fromEntries(KEYS.map((key) => [key, service()]));
  for (const html of await both(payload({ services, showServices: { ...flags(true), codex: false } }))) {
    assert.match(html, /Claude/);
    assert.doesNotMatch(html, /Codex/);
  }
  for (const html of await both(payload({ services, showServices: flags(false) }))) {
    assert.ok(html.includes(messages.allHidden));
    assert.doesNotMatch(html, /Claude|Codex|Antigravity|%<|연결된 서비스 없음/);
  }
});

test('settings problems are explained with fixed texts', async () => {
  for (const [changes, text] of [
    [{ settingsState: 'corrupt', resumeRequired: true }, /손상되어 기본 설정으로/],
    [{ settingsState: 'unreadable' }, /읽을 수 없습니다/],
    [{ settingsState: 'unsupported' }, /다른 버전에서 만든/],
    [{ settingsState: 'unavailable' }, /설정을 저장할 수 없습니다\. 설정 폴더와 settings\.json의 쓰기 권한, 읽기 전용 속성을 확인하세요/],
    [{ resumeRequired: true, enabledServices: { claude: true } }, /지금 동기화를 눌러 조회를 시작하세요/],
    [{ settingsState: 'corrupt', runState: 'on' }, /시작 항목은 남아 있습니다/],
    [{ runState: 'conflict' }, /현재 위치와 다르게 등록/],
    [{ runState: 'unknown' }, /상태를 확인하지 못했습니다/],
  ]) {
    assert.match(await render('popup', payload({ enabledServices: flags(false), ...changes })), text);
  }
  // With nothing connected the button is off, so nobody is told to press it.
  assert.doesNotMatch(await render('popup', payload({ enabledServices: flags(false), resumeRequired: true })), /지금 동기화를 눌러/);
});

test('the settings say of each service what can be done with it', async () => {
  const state = payload({
    enabledServices: { claude: true, codex: true },
    showServices: { ...flags(true), codex: false },
    autoRefresh: { codex: true, antigravity: true },
    refreshIntervalSec: { codex: 600, antigravity: 300 },
    services: { claude: service() },
  });
  const app = await load('popup', { getState: async () => state });
  const text = (id) => app.elements[id].textContent;
  const visible = (key) =>
    ['open', 'pick', 'reset', 'off', 'panel', 'refresh'].filter(
      (name) => !app.elements[`conn-${name}-${key}`]?.classList.contains('hidden') && app.elements[`conn-${name}-${key}`]
    );
  const show = (changes) => app.event({ ...state, settings: { ...state.settings, ...changes } });
  assert.deepEqual([text('conn-state-claude'), visible('claude')], ['연결됨', ['off']]);
  assert.equal(text('conn-state-codex'), '연결됨 · 화면에서만 숨김 (조회는 계속)');
  assert.deepEqual(visible('codex'), ['pick', 'reset', 'off', 'refresh']);
  assert.equal(app.elements['opt-interval-codex'].value, '600');
  assert.deepEqual([text('conn-state-antigravity'), visible('antigravity')], ['연결 안 됨', ['open']]);

  show({ autoRefresh: { codex: false } });
  assert.equal(text('conn-state-codex'), '연결됨 · 화면에서만 숨김 (자동 갱신 꺼짐)');
  show({ cliSetup: { codex: 'discoverOnce' } });
  assert.match(text('conn-state-codex'), /첫 동기화 때 설치 위치를 새로 찾습니다/);
  assert.deepEqual(visible('codex'), ['off', 'refresh']);
  show({ cliSetup: { codex: 'chooseRequired' } });
  assert.deepEqual(visible('codex'), ['pick', 'off', 'refresh']);
  // It is hidden, and the app says of the hidden ones whether any of them can be asked.
  for (const [hiddenSync, told] of [[undefined, '예약 중단'], [{ state: 'possible' }, '예약 조회가 중단되었습니다. 지금 동기화하거나 다시 연결하세요']]) {
    app.event({ ...state, snapshot: { ...state.snapshot, hiddenSync }, settings: { ...state.settings, retryRequiresUser: { codex: true } } });
    assert.equal(text('conn-notice-codex'), told);
  }
  assert.equal(text('conn-notice-antigravity'), '');

  // The four intervals in ascending order, the default marked.
  const rows = app.elements['connection-rows'].innerHTML;
  const options = [...rows.split('opt-interval-codex')[1].split('</select>')[0].matchAll(/value="(\d+)">([^<]+)/g)];
  assert.deepEqual(options.map(([, value, label]) => `${value} ${label}`), [
    '90 90초',
    '180 3분',
    '300 5분 (기본)',
    '600 10분',
  ]);
});

test('a connection is explained first, and its outcome is told where it was asked for', async () => {
  const answers = [];
  const calls = [];
  const app = await load('popup', {
    getState: async () => payload({ enabledServices: flags(false) }),
    connectService: async (...args) => (calls.push(['connect', ...args]), answers.shift()),
    relocateCli: async (...args) => (calls.push(['relocate', ...args]), answers.shift()),
  });
  const el = (id) => (app.elements[id] ??= element());
  const open = (key) => !el(`conn-panel-${key}`).classList.contains('hidden');
  const rows = el('connection-rows').innerHTML;
  assert.ok(rows.includes('기본 ChatGPT 구성이 아니거나 조직의 통신 조건을 확인할 수 없으면 Codex를 연결하지 마세요.'));
  assert.equal(count(rows, '연결하면 한 번 조회합니다. 직전 조회가 끝난 지 65초가 안 됐다면 이번 조회는 건너뛰고 나중에도 보충하지 않습니다. 자동 갱신은 꺼져 있습니다.'), 2);
  assert.equal(count(rows, '연결한 뒤 [지금 동기화]를 누르거나 자동 갱신을 켜세요.'), 1);
  assert.doesNotMatch(rows, /연결한 뒤 자동 갱신|기본 5분마다|conn-auto-/);
  assert.ok(rows.includes('AGY_CLI_DISABLE_AUTO_UPDATE=true'));
  assert.ok(rows.includes('%LOCALAPPDATA%\\tokusa\\claude-limits.json)에 저장하고, 연결을 해제하면 지웁니다.'));

  // Opening the explanation connects nothing. Only one is open at a time.
  el('conn-open-codex').fire('click');
  el('conn-open-claude').fire('click');
  assert.deepEqual([open('codex'), open('claude'), calls.length, app.sent.length], [false, true, 0, 0]);
  el('conn-cancel-claude').fire('click');
  assert.equal(open('claude'), false);

  const act = async (id, answer) => {
    answers.push(answer);
    el(id).fire('click');
    await settled();
    return JSON.parse(JSON.stringify(calls.pop()));
  };
  el('conn-open-codex').fire('click');
  const missing = { ok: false, installation: null, notice: 'missingCli' };
  assert.deepEqual(await act('conn-go-codex', missing), ['connect', 'codex', false]);
  assert.equal(el('conn-notice-codex').textContent, '도구를 찾을 수 없습니다');
  assert.equal(open('codex'), false);
  // It is still off: nothing about it on the screens.
  assert.doesNotMatch(app.html(), /Codex|도구를 찾을 수 없습니다/);
  const cancelled = { ok: false, installation: null, notice: null };
  assert.deepEqual(await act('conn-go-pick-codex', cancelled), ['connect', 'codex', true]);
  assert.equal(el('conn-notice-codex').textContent, '');
  assert.deepEqual(await act('conn-go-claude', { ok: true }), ['connect', 'claude', false]);
  assert.deepEqual(await act('conn-reset-codex', { ok: false, notice: 'notSaved' }), ['relocate', 'codex', false]);
  assert.equal(el('conn-notice-codex').textContent, '위치를 저장하지 못해 이전 상태를 유지합니다');
  assert.deepEqual(await act('conn-pick-antigravity', { ok: true }), ['relocate', 'antigravity', true]);
  el('conn-off-codex').fire('click');
  assert.deepEqual(JSON.parse(JSON.stringify(app.sent)), [{ enabledServices: { codex: false } }]);
});

test('sync now waits as long as it has to, and no longer', async () => {
  const failed = (changes) =>
    service({ status: 'error', errorCode: 'unavailable', fiveHour: null, weekly: null, ...changes });
  const retryAtMs = NOW + 5 * MINUTE;
  const codex = failed({ sync: { phase: 'failed', completedAtMs: NOW, retryAtMs, manualAtMs: NOW + 65_000 } });
  const free = failed({ sync: { ...codex.sync, manualAtMs: null } });
  const running = service({ sync: { phase: 'running', completedAtMs: NOW - MINUTE, retryAtMs: null } });
  const limited = failed({ errorCode: 'limited', sync: { phase: 'limited', completedAtMs: NOW, retryAtMs: NOW + 90_000, manualAtMs: NOW + 90_000 } });
  const button = async (services, now, changes = {}) => {
    const enabledServices = Object.fromEntries(Object.keys(services).map((key) => [key, true]));
    const app = await load('popup', { getState: async () => payload({ enabledServices, services, autoRefresh: flags(true), ...changes }) }, now);
    const button = app.elements['btn-refresh'];
    return [blocked(button), app.elements['sync-tip'].textContent, app.elements['dashboard-view'].innerHTML];
  };
  let [disabled, tip, html] = await button({ codex }, NOW + 64_000);
  assert.deepEqual([disabled, tip], [true, '지금 동기화\nCodex는 1초 뒤에 다시 조회할 수 있습니다.']);
  assert.match(html, /<li>Codex는 1초 뒤에 다시 조회할 수 있습니다.<\/li><li>Codex는 3분 56초 뒤에 자동으로 갱신합니다.</);
  assert.doesNotMatch(html, /제한/);
  [disabled, tip, html] = await button({ codex: free }, NOW + 65_000);
  assert.deepEqual([disabled, tip], [false, '지금 동기화']);
  assert.doesNotMatch(html, /다시 조회할 수/);
  assert.match(html, /<li>Codex는 3분 55초 뒤에 자동으로 갱신합니다.</);
  // Another service can be asked meanwhile, also one that is hidden.
  assert.deepEqual((await button({ codex, claude: service() }, NOW)).slice(0, 2), [
    false,
    '지금 동기화\nCodex는 1분 5초 뒤에 다시 조회할 수 있습니다.',
  ]);
  assert.equal((await button({ codex }, NOW, { enabledServices: { codex: true, antigravity: true } }))[0], false);
  assert.deepEqual((await button({ codex, claude: running }, NOW)).slice(0, 2), [true, '동기화 중…']);
  [disabled, tip, html] = await button({ claude: running, codex: running }, NOW);
  assert.deepEqual([disabled, tip], [true, '동기화 중…']);
  assert.equal(count(html, '<li>동기화 중…</li>'), 2);

  [disabled, tip, html] = await button({ codex: limited }, NOW);
  assert.deepEqual([disabled, tip], [true, '지금 동기화\nCodex는 1분 30초 뒤에 다시 조회할 수 있습니다.']);
  assert.match(html, /조회 제한 중입니다[\s\S]*<li>Codex는 1분 30초 뒤에 다시 조회할 수 있습니다.</);
  assert.doesNotMatch(html, /자동으로 갱신/);

  const later = { sync: { phase: 'failed', completedAtMs: NOW, retryAtMs: null } };
  html = (await button({ codex: failed(later) }, NOW, { autoRefresh: { codex: false } }))[2];
  assert.match(html, /<li>자동 갱신이 꺼져 있습니다. \[지금 동기화\]를 누르세요.</);
  html = (await button({ codex: failed(later) }, NOW, { retryRequiresUser: { codex: true } }))[2];
  assert.match(html, /<li>예약 중단</);
  html = (await button({ codex: service() }, NOW, { retryRequiresUser: { codex: true } }))[2];
  assert.match(html, /예약 조회가 중단되었습니다. 지금 동기화하거나 다시 연결하세요/);
  // What is off has not stopped.
  html = (await button({ codex: service() }, NOW, { retryRequiresUser: { codex: true }, autoRefresh: {} }))[2];
  assert.match(html, /<li>자동 갱신이 꺼져 있습니다. \[지금 동기화\]를 누르세요.</);
  assert.doesNotMatch(html, /중단/);
});

test('what a sync has done is told for five seconds, Claude explains itself', async () => {
  const html = async (key, svc, now) =>
    render('popup', payload({ enabledServices: { [key]: true }, services: { [key]: svc } }), now);
  const updated = service();
  for (const key of KEYS) {
    assert.match(await html(key, updated, NOW + 4999), /<li>방금 갱신됨</);
    assert.doesNotMatch(await html(key, updated, NOW + 5000), /방금 갱신됨/);
  }
  const same = service({ sync: { phase: 'unchanged', completedAtMs: NOW, retryAtMs: null }, observedAtMs: NOW - 3 * MINUTE });
  const text = await html('claude', same);
  assert.match(text, /새로 받은 값 없음[\s\S]*받은 값만 다시 읽습니다. 새 한도는 Claude Code 상태줄에서 전달됩니다./);
  assert.match(text, /최근 수신 \d{4}-\d\d-\d\d \d\d:\d\d \(3분 전\)/);
  const none = service({ status: 'idle', fiveHour: null, weekly: null, observedAtMs: null });
  assert.match(await html('claude', none), /Claude 한도 정보를 기다리고 있습니다[\s\S]*받은 값만 다시 읽습니다[\s\S]*관측 없음/);
  assert.doesNotMatch(await html('codex', none), /상태줄/);
});

test('Claude tells what to do until the first value, and the rest is in the README', async () => {
  const README = 'README.md의 ‘Claude 상태줄 등록과 되돌리기’';
  const CONNECT = `상태줄 방식으로 Claude 사용량을 보려면 연결 후 Claude Code에 상태줄 명령을 등록해야 합니다. ${README}를 확인하세요.`;
  const TITLE = 'Claude 한도 정보를 기다리고 있습니다';
  const WAITING = `Claude Code 상태줄 등록이 필요합니다. 이미 등록했다면 Claude Code에서 응답을 받은 뒤 다시 확인하세요. ${README}를 참고하세요.`;
  const CONNECTED = `Claude 상태줄 등록과 해제 방법은 ${README}에 있습니다.`;
  const DISCONNECT = `먼저 ${README}에 따라 원래 상태줄로 되돌린 뒤 연결을 끄세요.`;
  const none = { status: 'idle', fiveHour: null, weekly: null, observedAtMs: null, windowAvailability: { fiveHour: 'unknown', weekly: 'unknown' } };
  const never = { phase: 'idle', completedAtMs: null, retryAtMs: null };
  const running = { phase: 'running', completedAtMs: NOW, retryAtMs: null };
  const present = { fiveHour: 'present', weekly: 'unknown' };
  const on = { enabledServices: { claude: true } };
  const first = [TITLE, WAITING, DISCONNECT];
  const known = ['', CONNECTED, DISCONNECT];
  const cases = [
    ['not connected', { enabledServices: flags(false) }, null, ['', CONNECT, '']],
    ['only others', { enabledServices: { codex: true } }, null, ['', CONNECT, '']],
    ['read, and nothing in it', on, none, first],
    ['read again', on, { ...none, sync: { ...running, phase: 'unchanged' } }, first],
    ['being read again', on, { ...none, status: 'loading', sync: running }, first],
    // Nothing is known of the registration yet, or it has worked before.
    ['not read yet', on, { ...none, sync: never }, known],
    ['being read for the first time', on, { ...none, status: 'loading', sync: { ...never, phase: 'running' } }, known],
    ['could not be read', on, { ...none, status: 'error', errorCode: 'invalidData', sync: { ...running, phase: 'failed' } }, known],
    ['on hold', { ...on, resumeRequired: true }, none, known],
    ['0%', on, { weekly: null }, known],
    ['only the week', on, { fiveHour: null }, known],
    ['over', on, { ...none, observedAtMs: NOW - 60 * MINUTE, windowAvailability: present }, known],
    ['of a clock that was set back', on, { ...none, windowAvailability: present }, known],
    ['hidden', { ...on, showServices: { claude: false } }, null, known],
  ];
  for (const [what, settings, svc, guide] of cases) {
    const state = payload({ ...settings, services: svc ? { claude: service(svc) } : {} });
    const app = await load('popup', { getState: async () => state });
    const text = (part) => app.elements[`conn-guide-${part}`].textContent;
    assert.deepEqual(['title', 'text', 'end'].map(text), guide, what);
    const card = app.elements['dashboard-view'].innerHTML;
    assert.equal(card.includes(`<strong>${TITLE}</strong><p>${WAITING}</p>`), guide === first, what);
    assert.equal(count(card, '상태줄 등록'), guide === first ? 2 : 0, what);
    assert.doesNotMatch(await render('bar', state), /기다리고|README/, what);
  }
  // It follows what happens, without being opened anew.
  const waiting = payload({ ...on, services: { claude: service(none) } });
  const app = await load('popup', { getState: async () => waiting });
  const title = () => app.elements['conn-guide-title'].textContent;
  assert.equal(title(), TITLE);
  app.event(payload({ ...on, services: { claude: service() } }));
  assert.equal(title(), '');
  app.event(payload({ enabledServices: flags(false) }));
  assert.equal(app.elements['conn-guide-text'].textContent, CONNECT);
  app.event(waiting);
  assert.equal(title(), TITLE);

  const html = read('../frontend/popup.html');
  const sources = 'Claude는 상태줄 또는 설치한 Claude Code로 한도를 받습니다. CLI 조회의 통신과 설정·백업 변경 가능성은 README.md를 확인하세요.';
  assert.equal(count(html, `<p id="about-claude-sources" class="setting-help">${sources}</p>`), 1);
  assert.equal(count(html, `<p id="about-claude" class="setting-help">${CONNECTED}</p>`), 1);
  // The heading that the app names leads to the two guides, and every link between them opens.
  const pages = ['README.md', 'docs/claude-statusline.md', 'docs/claude-statusline-ai.md'];
  const section = read('../README.md').split('\n## Claude 상태줄 등록과 되돌리기\n')[1].split('\n## ')[0];
  assert.deepEqual([...section.matchAll(/\]\(([^)]+)\)/g)].map(([, to]) => to), pages.slice(1));
  const anchors = (text) => [...text.replace(/^```[\s\S]*?^```/gm, '').matchAll(/^#+ (.+)$/gm)]
    .map(([, title]) => title.toLowerCase().replace(/[^\p{L}\p{N} _-]/gu, '').replaceAll(' ', '-'));
  for (const page of pages) {
    const from = new URL(`../${page}`, import.meta.url);
    for (const [, to] of read(`../${page}`).matchAll(/\]\((?!https?:)([^)]+)\)/g)) {
      const url = new URL(to, from);
      const file = new URL(url.pathname, url);
      assert.ok(existsSync(file), `${page} ${to}`);
      if (url.hash) assert.ok(anchors(readFileSync(file, 'utf8')).includes(decodeURIComponent(url.hash.slice(1))), `${page} ${to}`);
    }
  }
  const app_ = html + ['popup.js', 'format-client.js', 'bar.js', 'tauri-bridge.js'].map((name) => read(`../frontend/${name}`)).join('');
  // The key of the settings of Claude Code. The app has a word like it for its own choice.
  assert.doesNotMatch(app_, /statusLine/);
  assert.doesNotMatch(app_, /tokusa-statusline|--wrap|settings\.json\.|clipboard|conn-guide"|<pre|복사/i);
});

test('the settings button is a gear: one line around eight teeth, and a hole', () => {
  const button = read('../frontend/popup.html').match(/<button id="btn-settings"[\s\S]*?<\/button>/)[0];
  assert.match(button, /class="icon-btn" type="button" aria-label="설정" aria-pressed="false" title="설정"/);
  assert.match(button, /<svg viewBox="0 0 20 20" width="15" height="15" fill="none" stroke="currentColor"[^>]* aria-hidden="true">/);
  assert.match(button, /<circle cx="10" cy="10" r="[\d.]+"\/>/);
  const lines = [...button.matchAll(/<path d="([^"]+)"/g)].map(([, line]) => line);
  assert.equal(lines.length, 1);
  assert.match(lines[0], /^M[^M]+Z$/, 'one closed line');
  // Two corners at the tip of every tooth, evenly around the middle.
  const points = [...lines[0].matchAll(/(-?[\d.]+) (-?[\d.]+)(?=[LAZ])/g)].map(([, x, y]) => [x - 10, y - 10]);
  const outer = points.filter(([x, y]) => Math.hypot(x, y) > 8);
  assert.equal(outer.length, 16);
  assert.equal(new Set(outer.map(([x, y]) => Math.round(((Math.atan2(y, x) * 4) / Math.PI + 8) % 8) % 8)).size, 8);
});

test('a limit without a reset time keeps its value', async () => {
  const antigravity = service({ weekly: { usedPercent: 40, resetAtMs: null, group: 'gemini' } });
  const state = payload({ enabledServices: { antigravity: true }, services: { antigravity } });
  const [bar, popup] = await both(state);
  assert.match(bar, /주간: 40% \(리셋 시각 미제공\)/);
  assert.match(popup, />40%<[\s\S]*리셋 시각 미제공[\s\S]*그룹 중 최대 사용률/);
  assert.equal(count(popup, '리셋 시각 미제공'), 1);
  state.settings.displayMode = 'remaining';
  for (const html of await both(state)) assert.match(html, />60%</);
});

test('limits without a reset time get old and end by the time of the observation alone', async () => {
  const open = { usedPercent: 40, resetAtMs: null, group: 'gemini' };
  const weekly = { usedPercent: 92, resetAtMs: NOW + 10 * MINUTE, group: 'gemini' };
  const state = payload({ enabledServices: { antigravity: true }, services: { antigravity: service({ fiveHour: open, weekly }) } });
  const at = async (age) => {
    const [bar, popup] = await both(state, NOW + age);
    return { bar, popup, tip: tooltip(bar), columns: [...bar.matchAll(/metric-val (\w+)">([^<]+)</g)].map(([, look, text]) => `${look} ${text}`) };
  };
  let seen = await at(0);
  assert.deepEqual(seen.columns, ['ok 40%', 'danger 92%']);
  assert.equal(count(seen.bar, 'metric-reset'), 1, 'no countdown for the one without a time');
  seen = await at(10 * MINUTE);
  assert.deepEqual(seen.columns, ['ok 40%', 'unknown —']);
  assert.equal(count(seen.bar, 'metric-reset'), 0);
  for (const [age, minutes] of [[15 * MINUTE, 15], [HOUR - 1000, 59]]) {
    seen = await at(age);
    assert.deepEqual(seen.columns, ['last 40%', 'unknown —']);
    assert.equal(count(onScreen(seen.bar), `>${minutes}분 전<`), 1);
    assert.match(seen.tip, /5시간: 40% \(리셋 시각 미제공\) \| 주간: — \| 마지막 값 · \d+분 전$/);
    assert.equal(count(seen.popup, '리셋 시각 미제공'), 1);
  }
  seen = await at(HOUR);
  assert.doesNotMatch(seen.bar + seen.popup, /%<|리셋 시각 미제공|마지막 값/);
  // Given, missing, and given again: no countdown of before is left.
  const app = await load('bar', { getState: async () => state });
  state.snapshot.services.antigravity.fiveHour = { ...open, resetAtMs: NOW + 2 * HOUR };
  app.event(state);
  assert.match(app.html(), /class="metric-reset">2h</);
  state.snapshot.services.antigravity.fiveHour = open;
  app.event(state);
  assert.doesNotMatch(app.html(), />2h</);
});

test('a limit that a service does not have cannot be chosen for the tray', async () => {
  const codex = service({ fiveHour: null, windowAvailability: { fiveHour: 'absent', weekly: 'present' } });
  const claude = service({ weekly: null, windowAvailability: { fiveHour: 'present', weekly: 'absent' } });
  const trayWindowByService = { claude: 'fiveHour', codex: 'fiveHour', antigravity: 'weekly' };
  const app = await load('popup', { getState: async () => payload({ services: { claude, codex }, trayWindowByService }) });
  const off = (key) => ['fiveHour', 'weekly'].filter((name) => app.elements[`opt-tray-${name}-${key}`].disabled);
  const note = (key) => app.elements[`tray-note-${key}`].textContent;
  assert.deepEqual([off('claude'), off('codex'), off('antigravity')], [['weekly'], ['fiveHour'], []]);
  assert.equal(note('claude'), '최근 상태줄 기록에 주간 한도가 없습니다');
  assert.equal(note('codex'), '최근 정상 응답에 5시간 한도가 없습니다\n현재는 기본 기준으로 표시 중입니다');
  assert.equal(note('antigravity'), '');
  assert.equal(app.elements['opt-tray-codex'].value, 'fiveHour', 'the saved choice stays');
  // It is offered again as soon as nobody knows better.
  codex.windowAvailability = { fiveHour: 'unknown', weekly: 'unknown' };
  app.event(payload({ services: { codex }, trayWindowByService }));
  assert.deepEqual([off('codex'), note('codex')], [[], '']);
});

test('a startup entry of another place is neither on nor off', async () => {
  const answers = ['notOurs', 'changedMeanwhile', 'failed', 'cancelled', 'settled'];
  const app = await load('popup', {
    getState: async () => payload({ runState: 'conflict' }),
    checkRunEntry: async () => answers.shift(),
  });
  const box = app.elements['opt-auto-launch'];
  const offered = () => !app.elements['run-check'].classList.contains('hidden');
  assert.deepEqual([box.indeterminate, offered()], [true, true]);
  const texts = [];
  while (answers.length) {
    app.elements['btn-run-check'].fire('click');
    await settled();
    texts.push(app.elements['run-notice'].textContent);
  }
  assert.match(texts[0], /다른 프로그램의 등록이라 바꾸지 않습니다/);
  assert.match(texts[1], /다시 확인하세요/);
  assert.match(texts[2], /바꾸지 못했습니다/);
  assert.deepEqual(texts.slice(3), ['', '']);
  for (const [runState, unsure] of [['unknown', true], ['off', false], ['on', false]]) {
    app.event(payload({ runState }));
    assert.deepEqual([box.indeterminate, offered()], [unsure, false]);
  }
});

test('a service that is taken out of the list is gone everywhere', async () => {
  const less = read('../frontend/format-client.js').replace(/ *\{ key: 'antigravity'.*\n/, '');
  const services = Object.fromEntries(KEYS.map((key) => [key, service()]));
  for (const page of ['bar', 'popup']) {
    const app = await load(page, { getState: async () => payload({ services }) }, NOW, less);
    const all = Object.values(app.elements).map((e) => e.innerHTML + e.textContent).join();
    assert.match(all, /Codex/);
    assert.doesNotMatch(all, /antigravity/i);
  }
});

test('text from outside never reaches the page', async () => {
  const mark = 'C:\\Users\\MARK MARK@example.com sk-MARK <img src=x onerror=MARK>';
  const bad = { plan: mark, message: mark, name: mark, source: mark, extras: { pools: [{ group: mark }] } };
  const states = [
    only({ ...bad, fiveHour: { usedPercent: mark, resetAtMs: mark, label: mark } }),
    only({ ...bad, status: 'error', errorCode: mark, fiveHour: null }),
    only({ ...bad, status: 'error', errorCode: 'constructor', fiveHour: null, weekly: null }),
    only({ ...bad, status: mark, sync: { phase: mark }, observedAtMs: mark }),
    { ...payload({ services: { [mark]: service(bad) }, error: mark }), message: mark },
  ];
  for (const state of states) {
    for (const html of await both(state)) assert.doesNotMatch(html, /MARK|example\.com|onerror|function/);
  }
});

/** The last part of the address of every picture that was asked for. */
const asked = (app) => app.images.map(({ src }) => src);
const looking = (taskbar, settings) => {
  const state = payload({ services: Object.fromEntries(KEYS.map((key) => [key, service()])), ...settings });
  Object.assign(state.taskbar, taskbar);
  return state;
};

test('each page takes the look that was decided for it', async () => {
  const state = looking({ barTheme: 'light', popupTheme: 'dark', barSurface: 'opaque' });
  for (const [page, theme] of [['bar', 'light'], ['popup', 'dark']]) {
    const app = await load(page, { getState: async () => state });
    assert.deepEqual({ ...app.root.dataset }, { theme, barSurface: 'opaque' });
    app.event(looking({ barTheme: 'highContrast', popupTheme: 'light', barSurface: 'highContrast' }));
    assert.equal(app.root.dataset.theme, page === 'bar' ? 'highContrast' : 'light');
  }
});

test('a symbol fits its ground, comes once, and gives way to letters', async () => {
  const state = looking({ barTheme: 'light', popupTheme: 'dark' });
  for (const [page, blossom] of [['bar', 'openai-black.png'], ['popup', 'openai-white.png']]) {
    const app = await load(page, { getState: async () => state });
    const files = ['claude.png', blossom, 'antigravity.png'].map((name) => `service-logos/${name}`);
    assert.deepEqual(asked(app), files);
    for (const short of ['CL', 'CX', 'AG']) assert.equal(count(app.html(), `svc-abbr">${short}<`), 1);
    assert.doesNotMatch(app.html(), /<img/);

    app.images[0].on.load();
    app.images[1].on.error();
    assert.equal(count(app.html(), 'src="service-logos/claude.png"'), 1);
    assert.equal(count(app.html(), '<img'), 1);
    assert.equal(count(app.html(), 'svc-abbr">CX<'), 1, 'no other file and no inversion');
    app.event(state);
    assert.equal(app.images.length, 3, 'asked once, also after a failure');

    app.event(looking({ barTheme: 'dark', popupTheme: 'light' }));
    const other = page === 'bar' ? 'openai-white.png' : 'openai-black.png';
    assert.deepEqual(asked(app).slice(3), [`service-logos/${other}`]);
  }
});

test('names need no pictures and have a short form', async () => {
  const app = await load('bar', { getState: async () => looking({}, { barAgentStyle: 'name' }) });
  assert.equal(app.images.length, 0);
  for (const [long, short] of [['Claude', 'CL'], ['Codex', 'CX'], ['Antigravity', 'AG']]) {
    assert.ok(app.html().includes(`<span class="long">${long}</span><span class="short">${short}</span>`));
  }
});

test('in high contrast a symbol is used only where it can be seen', async () => {
  const contrast = looking({ barTheme: 'highContrast', popupTheme: 'highContrast' });
  for (const page of ['bar', 'popup']) {
    for (const [ground, files] of [
      ['rgb(0, 0, 0)', ['claude.png', 'openai-white.png', 'antigravity.png']],
      ['rgb(255, 255, 255)', ['claude.png', 'openai-black.png']],
      ['rgb(217, 119, 87)', ['openai-black.png']],
      ['rgba(0, 0, 0, 0)', []],
    ]) {
      const app = await load(page, { getState: async () => contrast }, NOW, undefined, ground);
      assert.deepEqual(asked(app), files.map((name) => `service-logos/${name}`), ground);
    }
  }
});

test('the sync button turns during a sync, says why it does nothing, and then sends nothing', async () => {
  const running = service({ status: 'loading', sync: { phase: 'running', completedAtMs: null, retryAtMs: null } });
  const failed = (errorCode, retryAtMs) =>
    service({ status: 'error', errorCode, sync: { phase: 'failed', completedAtMs: NOW, retryAtMs, manualAtMs: errorCode === 'limited' ? retryAtMs : NOW + 65_000 } });
  const done = (ago) => service({ sync: { phase: 'updated', completedAtMs: NOW - ago, retryAtMs: null, manualAtMs: NOW - ago + 65_000 } });
  const claude = received(1, 2, { sync: { phase: 'updated', completedAtMs: NOW, retryAtMs: null, manualAtMs: NOW + 65_000 } });
  for (const [services, tip, turns, off] of [
    [{ codex: service() }, '지금 동기화', false, false],
    [{ codex: running }, '동기화 중…', true, true],
    // Claude can be read again while Codex is asked.
    [{ codex: running, claude: service() }, '동기화 중…', true, false],
    [{ codex: running, antigravity: failed('limited', NOW + 635_000) }, '동기화 중…', true, true],
    [{ codex: failed('unavailable', NOW + 5 * MINUTE) }, `지금 동기화\nCodex는 1분 5초 ${AGAIN}`, false, true],
    [{ codex: done(1000) }, `지금 동기화\nCodex는 1분 4초 ${AGAIN}`, false, true],
    [{ antigravity: done(64_999) }, `지금 동기화\nAntigravity는 1초 ${AGAIN}`, false, true],
    [{ codex: done(1000), antigravity: service() }, `지금 동기화\nCodex는 1분 4초 ${AGAIN}`, false, false],
    [{ codex: failed('limited', NOW + 635_000) }, `지금 동기화\nCodex는 10분 35초 ${AGAIN}`, false, true],
    // One line for each, beginning with the one that is free first.
    [
      { codex: failed('unavailable', null), antigravity: failed('limited', NOW + 30_000) },
      `지금 동기화\nAntigravity는 30초 ${AGAIN}\nCodex는 1분 5초 ${AGAIN}`,
      false,
      true,
    ],
    [
      { claude, codex: done(20_000), antigravity: done(5000) },
      `지금 동기화\nCodex는 45초 ${AGAIN}\nAntigravity는 1분 0초 ${AGAIN}\nClaude는 1분 5초 ${AGAIN}`,
      false,
      true,
    ],
    [{ claude, codex: done(20_000), antigravity: service() }, `지금 동기화\nCodex는 45초 ${AGAIN}\nClaude는 1분 5초 ${AGAIN}`, false, false],
    [{}, '지금 동기화 · 연결 안 됨', false, true],
  ]) {
    const enabledServices = Object.fromEntries(Object.keys(services).map((key) => [key, true]));
    const claudeSource = services.claude === claude ? 'cli' : 'statusline';
    const state = payload({ enabledServices, services, claudeSource });
    let asked = 0;
    const app = await load('popup', { getState: async () => state, refresh: async () => ((asked += 1), state) });
    const button = app.elements['btn-refresh'];
    assert.deepEqual(
      [app.elements['sync-tip'].textContent, button.classList.contains('spinning'), blocked(button)],
      [tip, turns, off]
    );
    await button.fire('click');
    assert.equal(asked, off ? 0 : 1, tip);
    assert.equal(app.elements['brand-dot'].classList.contains('off'), tip.includes('연결 안 됨'));
  }
  // It has no text, its name is always the same, and it is never `disabled`, which would keep the
  // keyboard away from it.
  const [, tag, inside] = read('../frontend/popup.html').match(/(<button id="btn-refresh"[^>]*>)(.*?)<\/button>/s);
  assert.match(tag, / aria-label="지금 동기화" aria-describedby="sync-tip">$/);
  assert.equal(inside.replace(/<[^>]*>/g, '').trim(), '');
  assert.doesNotMatch(read('../frontend/popup.js'), /btnRefresh\.(disabled|title|setAttribute\('aria-label')/);
});

test('the sync button does what the menu does, also if a service is hidden', async () => {
  const failed = service({
    status: 'error',
    errorCode: 'unavailable',
    sync: { phase: 'failed', completedAtMs: NOW, retryAtMs: null, manualAtMs: NOW + 65_000 },
  });
  const running = service({ status: 'loading', sync: { phase: 'running', completedAtMs: null, retryAtMs: null } });
  const wait = (ms) => ({ state: 'waitUntil', atMs: NOW + ms });
  const codex = `Codex는 1분 5초 ${AGAIN}`;
  for (const [services, hiddenSync, tip, turns, off] of [
    [{}, wait(30_000), `지금 동기화\n30초 ${AGAIN}`, false, true],
    // It waits as long as the app says so.
    [{}, wait(0), `지금 동기화\n1초 ${AGAIN}`, false, true],
    [{}, { state: 'possible' }, '지금 동기화', false, false],
    [{}, { state: 'running' }, '동기화 중…', true, true],
    // A hidden one only if it is the first to be free, and without its name.
    [{ codex: failed }, wait(30_000), `지금 동기화\n30초 ${AGAIN}\n${codex}`, false, true],
    [{ codex: failed }, wait(90_000), `지금 동기화\n${codex}`, false, true],
    [{ codex: failed }, { state: 'possible' }, `지금 동기화\n${codex}`, false, false],
    [{ claude: service() }, wait(30_000), '지금 동기화', false, false],
    // Up to the last millisecond, and at the same time as one that can be seen.
    [{}, wait(1), `지금 동기화\n1초 ${AGAIN}`, false, true],
    [{ codex: failed }, wait(1), `지금 동기화\n1초 ${AGAIN}\n${codex}`, false, true],
    [{ codex: failed }, wait(64_999), `지금 동기화\n1분 5초 ${AGAIN}\n${codex}`, false, true],
    [{ codex: failed }, wait(65_000), `지금 동기화\n${codex}`, false, true],
    // To turn and to be of use are two things.
    [{ claude: running }, { state: 'possible' }, '동기화 중…', true, false],
    [{ claude: running }, wait(30_000), '동기화 중…', true, true],
    [{ claude: service() }, { state: 'running' }, '동기화 중…', true, false],
    [{ codex: failed }, { state: 'running' }, '동기화 중…', true, true],
    // Without a word about the hidden ones only the others count.
    [{ codex: failed }, undefined, `지금 동기화\n${codex}`, false, true],
    [{}, undefined, '지금 동기화\n설정에서 연결을 확인하세요', false, true],
  ]) {
    const enabledServices = { ...Object.fromEntries(Object.keys(services).map((key) => [key, true])), antigravity: true };
    const state = payload({ enabledServices, services, showServices: { ...flags(true), antigravity: false } });
    state.snapshot.hiddenSync = hiddenSync;
    let asked = 0;
    const app = await load('popup', { getState: async () => state, refresh: async () => ((asked += 1), state) });
    const button = app.elements['btn-refresh'];
    assert.deepEqual(
      [app.elements['sync-tip'].textContent, button.classList.contains('spinning'), blocked(button)],
      [tip, turns, off]
    );
    await button.fire('click');
    assert.equal(asked, off ? 0 : 1, tip);
    assert.doesNotMatch(app.html(), /Antigravity|svc-abbr">AG/);
  }
});

test('the sync button follows a service that is hidden, shown again and disconnected', async () => {
  const limited = service({
    status: 'error',
    errorCode: 'limited',
    sync: { phase: 'limited', completedAtMs: NOW, retryAtMs: NOW + 30_000, manualAtMs: NOW + 30_000 },
  });
  const state = (shown, on, snapshot) => {
    const all = payload({ enabledServices: { codex: on }, showServices: { ...flags(true), codex: shown } });
    return { ...all, snapshot: { ...all.snapshot, ...snapshot } };
  };
  const seen = state(true, true, { services: { codex: limited } });
  const hidden = state(false, true, { hiddenSync: { state: 'waitUntil', atMs: NOW + 30_000 } });
  const app = await load('popup', { getState: async () => seen });
  const button = app.elements['btn-refresh'];
  const long = `지금 동기화\nCodex는 30초 ${AGAIN}`;
  for (const [next, tip, off, text] of [
    [seen, long, true, 'Codex'],
    [hidden, `지금 동기화\n30초 ${AGAIN}`, true, '표시할 서비스 없음'],
    [seen, long, true, 'Codex'],
    [hidden, `지금 동기화\n30초 ${AGAIN}`, true, '표시할 서비스 없음'],
    [state(false, false, {}), '지금 동기화 · 연결 안 됨', true, '연결 안 됨'],
    [state(true, true, { services: { codex: service() } }), '지금 동기화', false, 'Codex'],
  ]) {
    app.event(next);
    assert.deepEqual([app.elements['sync-tip'].textContent, blocked(button)], [tip, off]);
    assert.ok(app.html().includes(text));
    if (text !== 'Codex') assert.doesNotMatch(app.html(), /Codex|svc-abbr">CX|제한/);
  }
});

test('a CLI that does not end is told as that everywhere, and keeps only itself from being asked', async () => {
  const at = NOW + 10 * MINUTE;
  const TITLES = { claude: 'Claude', codex: 'Codex', antigravity: 'Antigravity' };
  const none = { fiveHour: null, weekly: null, observedAtMs: null };
  const late = (errorCode = 'cleanupDelayed', changes = {}) =>
    service({ status: 'error', errorCode, sync: { phase: 'cleanupDelayed', completedAtMs: null, retryAtMs: null, manualAtMs: null }, ...changes });
  const running = service({ status: 'loading', sync: { phase: 'running', completedAtMs: null, retryAtMs: null } });
  const rests = service({ sync: { phase: 'updated', completedAtMs: at, retryAtMs: null, manualAtMs: at + 65_000 } });
  for (const key of KEYS) {
    const [other, third] = KEYS.filter((name) => name !== key);
    const line = `${TITLES[key]}: 이전 조회 종료 확인 중`;
    let state;
    const [bar, popup] = [await load('bar', { getState: async () => payload() }), await load('popup', { getState: async () => payload() })];
    const look = (services, settings = {}, hiddenSync = undefined, now = at) => {
      const enabledServices = Object.fromEntries(Object.keys(services).map((name) => [name, true]));
      state = payload({ enabledServices, claudeSource: 'cli', autoRefresh: flags(true), ...settings, services });
      state.snapshot.hiddenSync = hiddenSync;
      for (const app of [bar, popup]) {
        app.now = now;
        app.event(state);
      }
      const button = popup.elements['btn-refresh'];
      const cards = popup.html().match(/<article[\s\S]*?<\/article>/g) ?? [];
      return {
        button: [popup.elements['sync-tip'].textContent, button.classList.contains('spinning'), blocked(button)],
        card: cards.find((html) => html.includes(`service-icon ${key}"`)) ?? '',
        all: `${bar.html()}\n${popup.html()}\n${popup.elements[`conn-notice-${key}`].textContent}`,
      };
    };
    // Alone, with and without its values, which get old as always.
    let seen = look({ [key]: late() });
    assert.deepEqual(seen.button, [`지금 동기화\n${line}`, false, true]);
    assert.match(seen.card, new RegExp(`>조회 오류<[\\s\\S]*>100%<[\\s\\S]*notice-box error">${DELAYED} · 이전 값<`));
    assert.doesNotMatch(seen.all, /동기화 중|초 뒤에|방금 갱신|누르세요|다시 시도/);
    assert.match(bar.html(), new RegExp(`title="${TITLES[key]} \\(${DELAYED} · 이전 값\\)[\\s\\S]*svc-age">이전 값<`));
    seen = look({ [key]: late() }, {}, undefined, NOW + 16 * MINUTE);
    assert.match(seen.card, new RegExp(`error">${DELAYED}<[\\s\\S]*마지막 값 · 16분 전`));
    seen = look({ [key]: late() }, {}, undefined, NOW + 60 * MINUTE);
    assert.doesNotMatch(seen.card, /%|마지막 값|이전 값/);
    seen = look({ [key]: late('cleanupDelayed', none) });
    assert.match(seen.card, new RegExp(`>조회 오류<[\\s\\S]*error">${DELAYED}<`));
    assert.match(bar.html(), new RegExp(`title="${TITLES[key]}: ${DELAYED} \\| 관측 없음"[\\s\\S]*offline-label">조회 오류<`));
    assert.doesNotMatch(seen.all, /동기화 중|아직 조회하지|누르세요|초 뒤에/);
    // An unexpected program is the better reason, and what is awaited stays next to the button.
    const held = { autoRefresh: flags(true), retryRequiresUser: { [key]: true } };
    seen = look({ [key]: late('unexpectedChild') }, held);
    assert.deepEqual(seen.button, [`지금 동기화\n${line}`, false, true]);
    assert.match(seen.card, new RegExp(`error">${messages.errors.unexpectedChild} · 이전 값<[\\s\\S]*<li>예약 중단</li>`));
    assert.doesNotMatch(seen.all, /이전 사용량 조회가 끝나지|누르세요|지금 동기화하거나|위치 재설정/);
    // Next to others: what one of these does comes first, and one that can be asked is asked.
    for (const [services, button] of [
      [{ [key]: late(), [other]: service() }, [`지금 동기화\n${line}`, false, false]],
      [{ [key]: late(), [other]: running }, ['동기화 중…', true, true]],
      [{ [key]: late(), [other]: running, [third]: service() }, ['동기화 중…', true, false]],
      [{ [key]: late(), [other]: rests }, [`지금 동기화\n${TITLES[other]}는 1분 5초 ${AGAIN}\n${line}`, false, true]],
      [{ [key]: late(), [other]: rests, [third]: service() }, [`지금 동기화\n${TITLES[other]}는 1분 5초 ${AGAIN}\n${line}`, false, false]],
    ]) {
      assert.deepEqual(look(services).button, button);
    }
    const all = KEYS.map((name) => `${TITLES[name]}: 이전 조회 종료 확인 중`).join('\n');
    assert.deepEqual(look(Object.fromEntries(KEYS.map((name) => [name, late()]))).button, [`지금 동기화\n${all}`, false, true]);
    // Hidden, nothing is known about it, and it does not count.
    const hides = (...names) => ({ enabledServices: flags(true), showServices: Object.fromEntries(KEYS.map((name) => [name, !names.includes(name)])) });
    const check = '지금 동기화\n설정에서 연결을 확인하세요';
    for (const [services, settings, hiddenSync, button] of [
      [{ [other]: service(), [third]: service() }, hides(key), undefined, ['지금 동기화', false, false]],
      [{ [other]: rests, [third]: rests }, hides(key), undefined, [`지금 동기화\n${[other, third].map((name) => `${TITLES[name]}는 1분 5초 ${AGAIN}`).join('\n')}`, false, true]],
      [{ [third]: late() }, hides(key, other), { state: 'possible' }, [`지금 동기화\n${TITLES[third]}: 이전 조회 종료 확인 중`, false, false]],
      [{}, hides(...KEYS), undefined, [check, false, true]],
      [{}, hides(...KEYS), { state: 'possible' }, ['지금 동기화', false, false]],
    ]) {
      seen = look(services, settings, hiddenSync);
      assert.deepEqual(seen.button, button);
      assert.equal(seen.card, '');
      assert.doesNotMatch(seen.all, new RegExp(`${TITLES[key]}(는|:| \\()`));
      if (!services[third]?.errorCode) assert.doesNotMatch(seen.all, /끝나지 않았습니다/);
    }
    // It goes on as soon as the app says so, and then waits like after every answer.
    look({ [key]: running });
    assert.deepEqual(look({ [key]: late(), [other]: service() }).button, [`지금 동기화\n${line}`, false, false]);
    seen = look({ [key]: rests, [other]: service() });
    assert.deepEqual(seen.button, [`지금 동기화\n${TITLES[key]}는 1분 5초 ${AGAIN}`, false, false]);
    assert.doesNotMatch(seen.all, /종료 확인|끝나지 않았습니다|조회 오류/);
  }
});

test('a percentage is rounded once, from the number that was received', async () => {
  for (const [used, asUsed, asRemaining] of [
    [89.44, 89, 11],
    [89.45, 89, 11],
    [89.49, 89, 11],
    [89.5, 90, 11],
    [89.99, 90, 10],
    [10.45, 10, 90],
    [0.45, 0, 100],
    [0, 0, 100],
    [100, 100, 0],
  ]) {
    for (const [displayMode, shown] of [['used', asUsed], ['remaining', asRemaining]]) {
      const limit = { usedPercent: used, resetAtMs: null };
      const services = { codex: service({ fiveHour: limit, weekly: limit }) };
      const state = payload({ enabledServices: { codex: true }, services, displayMode });
      const what = `${used} ${displayMode}`;
      const [bar, popup] = [await render('bar', state), await render('popup', state)];
      for (const html of [bar, popup]) assert.equal(count(html, `>${shown}%<`), 2, what);
      assert.ok(bar.includes(`5시간: ${shown}%`) && bar.includes(`주간: ${shown}%`), what);
      assert.equal(count(popup, `aria-valuenow="${shown}"`), 2, what);
    }
  }
});

test('the bar takes its look and its ground together, and the popup only shows the choice', async () => {
  const look = (barTheme, barSurface, on) =>
    looking({ barTheme, popupTheme: 'light', barSurface }, { transparentMiniBar: on });
  const app = await load('bar', { getState: async () => look('light', 'opaque', false) });
  const files = () => asked(app).filter((name) => name.includes('openai'));
  assert.deepEqual({ ...app.root.dataset }, { theme: 'light', barSurface: 'opaque' });
  assert.deepEqual(files(), ['service-logos/openai-black.png']);
  app.event(look('dark', 'transparent', true));
  assert.deepEqual({ ...app.root.dataset }, { theme: 'dark', barSurface: 'transparent' });
  assert.deepEqual(files(), ['service-logos/openai-black.png', 'service-logos/openai-white.png']);
  // Only the ground.
  app.event(look('dark', 'opaque', true));
  assert.deepEqual({ ...app.root.dataset }, { theme: 'dark', barSurface: 'opaque' });

  const popup = await load('popup', { getState: async () => look('light', 'opaque', false) });
  const [box, drawn] = [popup.elements['opt-bar-transparent'], popup.html()];
  assert.equal(box.checked, false);
  popup.event(look('dark', 'transparent', true));
  assert.deepEqual([box.checked, popup.root.dataset.theme, popup.html()], [true, 'light', drawn]);
  // Not saved: the state that comes back has the old choice.
  popup.event(look('light', 'opaque', false));
  assert.equal(box.checked, false);
  assert.match(
    read('../frontend/popup.html').split('>작업 표시줄 미니바</h2>')[1].split('<h2')[0],
    /<span>미니바 배경 투명<\/span>\s*<input id="opt-bar-transparent" type="checkbox">/
  );
});

test('the startup switch is gray while it is neither on nor off', async () => {
  for (const [runState, autoLaunch, mixed] of [
    ['on', true, false],
    ['off', false, false],
    ['conflict', true, true],
    ['unknown', false, true],
  ]) {
    const app = await load('popup', { getState: async () => payload({ runState, autoLaunch }) });
    const box = app.elements['opt-auto-launch'];
    assert.deepEqual([box.indeterminate, box.checked, Boolean(box.disabled)], [mixed, autoLaunch, false], runState);
  }
  assert.match(
    read('../frontend/popup.css'),
    /\.setting-row input\[type='checkbox'\]:indeterminate \{\s*accent-color: var\(--check-mixed\);\s*\}/
  );
  const mixed = [...read('../frontend/theme.css').matchAll(/--check-mixed: ([^;]+);/g)].map(([, color]) => color);
  assert.equal(mixed.pop(), 'Highlight', 'as before in high contrast');
  for (const color of mixed) assert.match(color, /^#(..)\1\1$/, 'gray');
});

test('a checkbox in dark shows the focus of the keyboard in a color that can be seen', () => {
  const css = read('../frontend/popup.css');
  assert.match(
    css,
    /\[data-theme='dark'\] input\[type='checkbox'\]:focus-visible \{\s*outline: 2px solid var\(--accent\);\s*outline-offset: 1px;\s*scroll-margin: 4px;\s*\}/
  );
  assert.match(css, /\[data-theme='light'\] :focus-visible \{\s*outline: 2px solid var\(--accent\);\s*outline-offset: 1px;\s*\}/);
  assert.equal(count(css, ':focus-visible'), 2, 'high contrast keeps what the browser draws');
});

test('the explanation of the sync button is there for the mouse and the keyboard, and Esc closes only it', async () => {
  let hidden = 0;
  const app = await load('popup', { getState: async () => payload(), hidePopup: () => (hidden += 1) });
  const { sync, 'btn-refresh': button, 'sync-tip': tip } = app.elements;
  const open = () => !tip.classList.contains('hidden');
  const escape = () => app.on.keydown({ key: 'Escape' });
  tip.classList.add('hidden'); // As in the page.
  sync.fire('mouseenter');
  assert.equal(open(), true);
  sync.fire('mouseleave');
  assert.equal(open(), false);
  button.fire('focus');
  sync.fire('mouseenter');
  sync.fire('mouseleave');
  assert.equal(open(), true, 'the keyboard is still there');
  sync.fire('mouseenter');
  button.fire('blur');
  assert.equal(open(), true, 'the mouse is still there');
  escape();
  assert.deepEqual([open(), hidden], [false, 0]);
  button.fire('blur');
  assert.equal(open(), false, 'closed is closed');
  escape();
  assert.equal(hidden, 1);
  // A click with the mouse gives the focus too, but does not keep it open.
  button.matches = () => false;
  sync.fire('mouseenter');
  button.fire('focus');
  sync.fire('mouseleave');
  assert.equal(open(), false);
  sync.fire('mouseenter');
  app.on.blur();
  assert.equal(open(), false, 'the popup was hidden under the mouse');
});

test('bars keep the color of the service up to 90% of use, whichever way it is shown', async () => {
  const look = (used) => (used === null ? 'unknown' : used >= 90 ? 'danger' : 'ok');
  for (const theme of ['dark', 'light']) {
    for (const key of KEYS) {
      for (const displayMode of ['used', 'remaining']) {
        for (const used of [0, 59.9, 60, 84.9, 85, 89.9, 89.99, 90, 90.1, 100, null]) {
          for (const name of ['fiveHour', 'weekly']) {
            // The other limit is always on the other side, so that each is judged by its own number.
            const other = name === 'fiveHour' ? 'weekly' : 'fiveHour';
            const across = used >= 90 ? 89 : 90;
            const limit = (usedPercent) => (usedPercent === null ? null : { usedPercent, resetAtMs: null });
            const svc = service({ [name]: limit(used), [other]: limit(across) });
            const state = payload({ enabledServices: { [key]: true }, services: { [key]: svc }, displayMode });
            state.taskbar = { ...state.taskbar, barTheme: theme, popupTheme: theme };
            const wanted = name === 'fiveHour' ? [look(used), look(across)] : [look(across), look(used)];
            const what = [theme, key, displayMode, used, name].join(' ');
            for (const [page, bar, number] of [
              ['popup', 'progress-fill', 'window-pct'],
              ['bar', 'mini-fill', 'metric-val'],
            ]) {
              const html = await render(page, state);
              const classes = (part) => [...html.matchAll(new RegExp(`class="${part} (\\w+)`, 'g'))].map(([, it]) => it);
              assert.deepEqual(classes(bar), wanted, `${page} ${what}`);
              assert.deepEqual(classes(number), wanted, `${page} ${what}`);
              // What is shown is rounded all the same.
              if (used === 89.99) assert.ok(html.includes(displayMode === 'used' ? '>90%<' : '>10%<'), what);
            }
          }
        }
      }
    }
  }
  // The same limit as for the icon, and only the numbers that are red have a color of their own.
  assert.match(read('../src-tauri/src/tray_icon.rs'), /const WARN_FROM: f64 = 90\.0;/);
  for (const [page, bar, number] of [['popup', 'progress-fill', 'window-pct'], ['bar', 'mini-fill', 'metric-val']]) {
    const css = read(`../frontend/${page}.css`);
    for (const key of KEYS) assert.ok(css.includes(`.${bar}.ok.${key} { background: var(--${key}-progress-ok); }`));
    assert.match(css, new RegExp(`\\.${bar}\\.danger \\{ background: var\\(--(sev|progress)-danger\\); \\}`));
    assert.match(css, new RegExp(`\\.${number}\\.danger \\{\\s*color: var\\(--sev-danger\\);`));
    assert.doesNotMatch(css, new RegExp(`\\.(${bar}|${number})\\.(warn|ok) \\{`));
  }
});

test('all colors are in theme.css, and Codex is green everywhere', () => {
  const COLOR = /#[0-9a-f]{3,8}\b|rgba?\([^)]*\)/gi;
  for (const page of ['bar', 'popup']) assert.deepEqual(read(`../frontend/${page}.css`).match(COLOR), null);
  const block = (selector) => {
    const css = read('../frontend/theme.css');
    const start = css.indexOf(`\n${selector} {`);
    assert.ok(start >= 0, selector);
    return css.slice(start, css.indexOf('\n}', start));
  };
  const codex = (selector) => block(selector).match(/--codex-progress-ok: (.*);/)[1];
  assert.equal(codex("[data-page='bar']"), '#22c39a');
  assert.equal(codex("[data-page='popup']"), 'linear-gradient(90deg, #10a37f, #38d9a9)');
  assert.equal(codex("[data-page][data-theme='light']"), '#0a7d61');
  assert.equal(codex("[data-page][data-theme='highContrast']"), 'CanvasText');
  const used = ['bar', 'popup'].map((page) => read(`../frontend/${page}.css`)).join('');
  const unused = [...new Set(read('../frontend/theme.css').match(/--[a-z-]+(?=:)/g))].filter((name) => !used.includes(`var(${name})`));
  assert.deepEqual(unused, []);
  const names = (css) => new Set(css.match(/--[a-z-]+(?=:)/g));
  const light = names(block("[data-page][data-theme='light']"));
  const contrast = names(block("[data-page][data-theme='highContrast']"));
  for (const page of ['bar', 'popup']) {
    const own = (look) => names(block(`[data-page='${page}'][data-theme='${look}']`));
    // What stays as it is in light: the ground and edge of a transparent bar, the colors of the dot.
    const same = ['--bar-ground', '--bar-edge', '--claude', '--codex', '--antigravity'];
    const missing = (all) => [...names(block(`[data-page='${page}']`))].filter((name) => !all.has(name));
    assert.deepEqual(missing(new Set([...light, ...own('light'), ...same])), []);
    const dot = ['--claude', '--codex', '--antigravity'];
    assert.deepEqual(missing(new Set([...contrast, ...own('highContrast'), ...dot])), []);
  }
});

// --- The last value of Claude ---

const WAITING_FOR_NEXT = 'Claude Code에서 새 값을 기다리는 중입니다.';
const HOUR = 60 * MINUTE;
const NEVER = '아직 조회하지 않았습니다';
const ASK = '자동 갱신이 꺼져 있습니다. [지금 동기화]를 누르세요.';
/** What is said below a last value while everything is as it is at first. */
const NEXT = { claude: WAITING_FOR_NEXT, codex: ASK, antigravity: ASK };
/** Ages, and the minutes that are told of them. */
const AGES = {
  claude: [[0, null], [299_999, null], [300_000, null], [300_001, 5], [359_999, 5], [360_000, 6], [899_999, 14], [900_000, 15], [3_599_999, 59]],
  codex: [[0, null], [300_001, null], [599_999, null], [600_000, null], [899_999, null], [900_000, 15], [959_999, 15], [960_000, 16], [3_599_999, 59]],
};
AGES.antigravity = AGES.codex;
/** Both limits, received right now, and what the bar shows of them. */
const received = (five = 82, week = 81, changes = {}) =>
  service({
    sync: { phase: 'unchanged', completedAtMs: NOW, retryAtMs: null },
    fiveHour: five === null ? null : { usedPercent: five, resetAtMs: NOW + 2 * HOUR },
    weekly: week === null ? null : { usedPercent: week, resetAtMs: NOW + 36 * HOUR },
    ...changes,
  });
const classes = (html, part) => [...html.matchAll(new RegExp(`class="${part} ([^"]+)"`, 'g'))].map(([, it]) => it);
const tooltip = (bar) => bar.match(/title="([^"]*)"/)[1];
const card = (popup) => popup.match(/<article[\s\S]*<\/article>/)[0];
/** The bar without what `bar.css` hides there. */
const onScreen = (bar, once) =>
  bar.replace(once ? /<span class="metric-reset age last">[^<]*<\/span>/g : /<span class="svc-age age last">[^<]*<\/span>/g, '').replace(/title="[^"]*"/g, '');

test('a value becomes a last value by the time of its service and ends after sixty minutes', async () => {
  for (const key of KEYS) {
    const state = onlyOf(key, received(82, 95));
    const seen = key === 'claude' ? '최근 수신' : '최근 관측';
    for (const [age, minutes] of AGES[key]) {
      // Whatever the app said when it sent this: the page may be open for long.
      for (const status of ['ok', 'stale']) {
        state.snapshot.services[key].status = status;
        const [bar, popup] = await both(state, NOW + age);
        const looks = minutes === null ? ['ok', 'danger'] : ['last', 'last'];
        const what = `${key} ${age} ${status}`;
        assert.deepEqual(classes(bar, 'mini-fill'), looks.map((look) => `${look} ${key}`), what);
        assert.deepEqual(classes(bar, 'metric-val'), looks);
        assert.deepEqual(classes(popup, 'progress-fill'), looks.map((look) => `${look} ${key}`));
        assert.deepEqual(classes(popup, 'window-pct'), looks);
        assert.deepEqual(classes(popup, 'status-tag'), [minutes === null ? 'ok' : 'last']);
        assert.doesNotMatch(bar + popup, /오래된 값|이전 값/);
        assert.equal(count(popup, '초기화: '), 2, 'the popup keeps the time until the reset');
        assert.equal(count(tooltip(bar), '후 초기화'), 2);
        if (minutes === null) {
          assert.match(popup, />연결됨</);
          assert.doesNotMatch(bar + popup, /마지막 값|기다리는 중/);
          assert.match(tooltip(bar), new RegExp(`\\| ${seen} \\d{4}-\\d\\d-\\d\\d \\d\\d:\\d\\d \\(\\d+분 전\\)$`));
          assert.equal(count(bar, 'class="metric-reset"'), 2);
        } else {
          const text = `마지막 값 · ${minutes}분 전`;
          assert.ok(popup.includes(`<span class="status-tag last">${text}</span>`), 'no mark and no green');
          assert.equal(count(card(popup), '분 전'), 1);
          assert.equal(count(popup, `<li class="last">${NEXT[key]}</li>`), 1);
          assert.doesNotMatch(popup, /연결됨|●|방금 갱신됨|새로 받은 값 없음|받은 값만 다시|최근 수신|최근 관측/);
          assert.ok(tooltip(bar).endsWith(` | ${text}`), tooltip(bar));
          assert.equal(count(tooltip(bar), '분 전'), 1);
          assert.equal(count(onScreen(bar), `>${minutes}분 전<`), 2, 'instead of the time until the reset');
          assert.doesNotMatch(bar, /class="metric-reset"/);
        }
      }
    }
    const [bar, popup] = await both(state, NOW + HOUR);
    assert.match(tooltip(bar), new RegExp(`: 대기 \\| ${seen} \\d{4}-\\d\\d-\\d\\d \\d\\d:\\d\\d$`));
    assert.match(popup, />대기</);
    assert.doesNotMatch(bar + popup, /%<|마지막 값|기다리|상태줄 등록이 필요/);
  }
});

test('the pages judge the time as the app does', async () => {
  const { windowFreshness } = (await load('bar', { getState: async () => only() })).window.UsageFormat;
  const none = { state: 'hidden', ageMs: null, minutes: null, displayAtMs: null };
  // Claude gets old like the others if its CLI is asked.
  for (const [key, claudeSource, ages] of [['claude', 'cli', AGES.codex], ['claude', undefined, AGES.claude], ...KEYS.map((key) => [key, 'statusline', AGES[key]])]) {
    const at = (key, ...args) => ({ ...windowFreshness(key, { claudeSource }, ...args) });
    for (const [age, minutes] of ages) {
      const expected = { state: minutes === null ? 'fresh' : 'stale', ageMs: age, minutes: Math.floor(age / MINUTE), displayAtMs: NOW };
      assert.deepEqual(at(key, NOW, null, NOW + age), expected);
      assert.deepEqual(at(key, NOW, NOW + age + 1, NOW + age), expected);
      // What has ended keeps its time.
      assert.deepEqual(at(key, NOW, NOW + age, NOW + age), { ...expected, state: 'hidden' });
    }
    assert.deepEqual(at(key, NOW, null, NOW + HOUR), { state: 'hidden', ageMs: HOUR, minutes: 60, displayAtMs: NOW });
    for (const observed of [NOW + 1, null, undefined, NaN, Infinity, -1, '5']) assert.deepEqual(at(key, observed, null, NOW), none);
  }
  const rust = read('../src-tauri/src/models.rs');
  assert.match(rust, /ServiceId::Claude if source == ClaudeSource::Statusline => age > CLAUDE_FRESH_MS,\s*_ => age >= STALE_AFTER_MS,/);
  for (const [name, minutes] of [['CLAUDE_FRESH_MS', 5], ['STALE_AFTER_MS', 15], ['HIDE_AFTER_MS', 60]]) {
    assert.match(rust, new RegExp(`const ${name}: i64 = ${minutes} \\* MINUTE_MS;`));
  }
});

test('pages that stay open follow the time, and a new value brings everything back', async () => {
  for (const key of KEYS) {
    for (const [page, every] of [['bar', 15_000], ['popup', 1000]]) {
      const app = await load(page, { getState: async () => onlyOf(key, received()) });
      assert.deepEqual(app.ticks.map(({ ms }) => ms), [every]);
      const at = (age) => {
        app.now = NOW + age;
        app.ticks[0].run();
        return app.html();
      };
      const fresh = at(0);
      for (const [age, minutes] of AGES[key]) {
        if (minutes === null) assert.doesNotMatch(at(age), /마지막 값/);
        else assert.equal(count(at(age), `마지막 값 · ${minutes}분 전`), 1, page);
      }
      assert.doesNotMatch(at(HOUR), /마지막 값|%</);
      // The clock goes back by a minute: judged anew, from the same time.
      assert.equal(count(at(HOUR - MINUTE), '마지막 값 · 59분 전'), 1);
      assert.doesNotMatch(at(HOUR), /마지막 값|%</);
      // The same numbers again, or others. Those from 90 on are red at once.
      for (const used of [82, 92]) {
        const next = received(used);
        const shift = 10 * HOUR;
        next.observedAtMs += shift;
        next.sync.completedAtMs += shift;
        for (const name of ['fiveHour', 'weekly']) next[name].resetAtMs += shift;
        at(16 * MINUTE);
        app.now = NOW + shift;
        app.event(onlyOf(key, next));
        const plain = (html) => html.replace(/\d{4}-\d\d-\d\d \d\d:\d\d|(오늘|내일|\d+\/\d+\(.\)) (오전|오후) \d+:\d\d/g, '');
        if (used === 82) assert.equal(plain(app.html()), plain(fresh), page);
        assert.doesNotMatch(app.html(), /마지막 값|class="[^"]*\blast\b/);
        const number = page === 'bar' ? 'metric-val' : 'window-pct';
        assert.deepEqual(classes(app.html(), number), [used === 92 ? 'danger' : 'ok', 'ok']);
        app.event(onlyOf(key, received()));
      }
    }
  }
});

test('every last value is gray, whatever is used, and each has its own end', async () => {
  for (const key of KEYS) {
    const late = NOW + (key === 'claude' ? 6 : 16) * MINUTE;
    const minutes = (late - NOW) / MINUTE;
    for (const displayMode of ['used', 'remaining']) {
      for (const [five, week] of [[0, 89.99], [90, 92], [100, 0], [89, 92], [92, 89]]) {
        const state = onlyOf(key, received(five, week));
        state.settings.displayMode = displayMode;
        const [bar, popup] = await both(state, late);
        const [before, popupBefore] = await both(state, NOW);
        const gray = ['last', 'last'];
        assert.deepEqual(classes(bar, 'metric-val'), gray);
        assert.deepEqual(classes(popup, 'window-pct'), gray);
        assert.deepEqual(classes(bar, 'mini-fill').map((it) => it.split(' ')[0]), gray);
        assert.deepEqual(classes(popup, 'progress-fill').map((it) => it.split(' ')[0]), gray);
        assert.equal(count(onScreen(bar), `>${minutes}분 전<`), 2);
        // The same numbers and the same length as before.
        const numbers = (html) => [...html.matchAll(/>(\d+%)<|style="(width:[^"]+)"/g)].map(([, a, b]) => a ?? b);
        assert.deepEqual(numbers(bar), numbers(before));
        assert.deepEqual(numbers(popup), numbers(popupBefore));
      }
    }
    // One limit has reset: a dash without an age. The other one goes on.
    const state = onlyOf(key, received(82, 95, { fiveHour: { usedPercent: 82, resetAtMs: late } }));
    const [bar, popup] = await both(state, late);
    assert.deepEqual(classes(bar, 'metric-val'), ['unknown', 'last']);
    assert.deepEqual(classes(popup, 'window-pct'), ['unknown', 'last']);
    assert.equal(count(onScreen(bar), `>${minutes}분 전<`), 1);
    assert.ok(popup.includes(`마지막 값 · ${minutes}분 전`));
    // Of the two only the one that has reset is shown.
    state.settings.showWindows = { fiveHour: true, weekly: false };
    for (const barCompact of [false, true]) {
      state.settings.barCompact = barCompact;
      assert.doesNotMatch(await render('bar', state, late), /분 전|이전 값/);
    }
  }
});

test('the age is told once where the bar has no room for it in each column', async () => {
  const late = NOW + 59 * MINUTE;
  for (const [changes, once, times] of [
    [{}, false, 2],
    [{ barShowProgress: false }, false, 2],
    [{ showWindows: { fiveHour: false, weekly: true } }, false, 1],
    [{ barCompact: true }, true, 1],
    [{ barCompact: true, showWindows: { fiveHour: true, weekly: false } }, true, 1],
  ]) {
    for (const key of KEYS) {
      const state = onlyOf(key, received());
      Object.assign(state.settings, changes);
      const bar = await render('bar', state, late);
      assert.equal(count(onScreen(bar, once), '>59분 전<'), times, JSON.stringify(changes));
      assert.equal(count(bar, 'metric-reset'), once ? 0 : times);
    }
    // All three together: each tells its own once more.
    const all = payload({ services: Object.fromEntries(KEYS.map((key) => [key, received(100, 100)])) });
    Object.assign(all.settings, changes);
    assert.equal(count(onScreen(await render('bar', all, late), once), '>59분 전<'), 3 * times);
  }
  const css = read('../frontend/bar.css');
  assert.match(css, /\.bar-pill:not\(\.compact, \.narrow\) \.svc-age\.last,\s*\.bar-pill\.narrow \.metric-reset\.last \{\s*display: none;/);
  assert.match(css, /\.age\.last::after \{\s*content: '59분 전';/);
});

test('a last value of one service changes nothing of the others', async () => {
  for (const [i, key] of KEYS.entries()) {
    const pages = async (observedAtMs) => {
      const services = Object.fromEntries(KEYS.map((other) => [other, received(82, 95)]));
      services[key].observedAtMs = observedAtMs;
      return both(payload({ services }));
    };
    const [fresh, old] = [await pages(NOW), await pages(NOW - 17 * MINUTE)];
    const parts = ([bar, popup]) => [bar.split('<div class="svc-seg"').slice(1), popup.split('<article').slice(1)];
    const [before, after] = [parts(fresh), parts(old)];
    for (const page of [0, 1]) {
      for (const other of [0, 1, 2]) assert.equal(after[page][other] === before[page][other], other !== i, `${key} ${KEYS[other]}`);
      assert.match(after[page][i], /마지막 값 · 17분 전/);
    }
  }
});

test('what is said about a last value of Codex and Antigravity depends on what can happen next', async () => {
  const states = {
    codex: { status: 'error', errorCode: 'unavailable', sync: { phase: 'failed', completedAtMs: NOW + 14 * MINUTE, retryAtMs: NOW + 19 * MINUTE } },
    limited: { status: 'error', errorCode: 'limited', sync: { phase: 'limited', completedAtMs: NOW + 14 * MINUTE, retryAtMs: NOW + 20 * MINUTE, manualAtMs: NOW + 20 * MINUTE } },
    running: { sync: { phase: 'running', completedAtMs: NOW, retryAtMs: null } },
  };
  const any = /기다리는 중입니다|누르세요/;
  for (const key of ['codex', 'antigravity']) {
    const name = key === 'codex' ? 'Codex' : 'Antigravity';
    const next = `${name}는 4분 0초 ${BEGINS}`;
    const page = async (changes = {}, settings = {}, age = 16 * MINUTE) => {
      const svc = received(82, 92, changes);
      const state = onlyOf(key, svc);
      Object.assign(state.settings, { autoRefresh: { [key]: true } }, settings);
      // The app tells of no request that will not come.
      const goes = state.settings.autoRefresh[key] && !state.settings.retryRequiresUser?.[key] && svc.sync.phase !== 'running';
      svc.sync = { ...svc.sync, retryAtMs: goes ? svc.sync.retryAtMs ?? NOW + 20 * MINUTE : null };
      const [bar, popup] = await both(state, NOW + age);
      const own = popup.match(/<article[\s\S]*<\/article>/)?.[0] ?? '';
      return { bar, card: own, all: bar + popup, lines: [...own.matchAll(/<li( class="last")?>([^<]*)</g)].map(([, last, text]) => (last ? `* ${text}` : text)) };
    };
    const group = key === 'antigravity' ? ['그룹 중 최대 사용률'] : [];
    const off = { autoRefresh: { [key]: false } };
    const held = { retryRequiresUser: { [key]: true } };
    // As usual, and with the schedule off: that is said once, together with what to do.
    assert.deepEqual((await page()).lines, [`* ${next}`, ...group]);
    assert.deepEqual((await page({}, off)).lines, [`* ${ASK}`, ...group]);
    // Before that the same is said, but not as a part of the last value.
    assert.ok((await page({}, off, 15 * MINUTE - 1)).lines.includes(ASK));
    assert.ok((await page({}, {}, 15 * MINUTE - 1)).lines.includes(`${name}는 5분 1초 ${BEGINS}`));
    // Being asked, stopped, or both. Nobody is told to wait for the schedule, or to ask at once.
    for (const settings of [{}, off, held]) assert.deepEqual((await page(states.running, settings)).lines, ['동기화 중…', ...group]);
    assert.deepEqual((await page({}, held)).lines, ['예약 조회가 중단되었습니다. 지금 동기화하거나 다시 연결하세요', ...group]);
    assert.deepEqual((await page({}, { ...held, ...off })).lines, [`* ${ASK}`, ...group]);
    // The place of the program is not known yet: it is not asked by itself.
    assert.deepEqual((await page({}, { cliSetup: { [key]: 'discoverOnce' } })).lines, ['지금 동기화로 설치 위치를 확인하세요', ...group]);
    // Never what a request has just found.
    for (const phase of ['updated', 'unchanged']) {
      const { lines } = await page({ sync: { phase, completedAtMs: NOW + 16 * MINUTE, retryAtMs: null } });
      assert.deepEqual(lines, [`* ${next}`, ...group]);
    }
    // A limit: until when, and nothing else.
    const limited = await page(states.limited);
    assert.deepEqual(limited.lines, ['* 마지막 값 · 16분 전', `${name}는 4분 0초 ${AGAIN}`, ...group]);
    assert.doesNotMatch(limited.all, any);
    // On hold, hidden or disconnected there is no value.
    for (const settings of [{ resumeRequired: true }, { showServices: { [key]: false } }, { enabledServices: flags(false) }]) {
      assert.doesNotMatch((await page({}, settings)).all, /마지막 값|분 전|%<|기다리는 중|자동 갱신이 꺼져/);
    }
    // 92%, then an error, over the limit of 15 minutes, and 92% again.
    const failed = states.codex;
    let seen = await page(failed, {}, 15 * MINUTE - 1000);
    assert.deepEqual(classes(seen.card, 'status-tag'), ['error']);
    assert.match(seen.card, /잠시 후 다시 시도하세요 · 이전 값</);
    assert.match(seen.bar, /svc-age">이전 값</);
    assert.deepEqual(classes(seen.bar, 'metric-val'), ['ok', 'danger']);
    assert.deepEqual(classes(seen.card, 'window-pct'), ['ok', 'danger']);
    assert.doesNotMatch(seen.all, /마지막 값/);
    seen = await page(failed, {}, 15 * MINUTE);
    assert.deepEqual(classes(seen.card, 'status-tag'), ['error']);
    assert.match(seen.card, /notice-box error">잠시 후 다시 시도하세요<[\s\S]*<li class="last">마지막 값 · 15분 전<\/li>/);
    assert.equal(count(seen.card, '분 전'), 1);
    assert.deepEqual(classes(seen.bar, 'metric-val'), ['last', 'last']);
    assert.deepEqual(classes(seen.card, 'window-pct'), ['last', 'last']);
    assert.match(tooltip(seen.bar), /^\w+ \(잠시 후 다시 시도하세요\) \|.*\| 마지막 값 · 15분 전$/);
    assert.doesNotMatch(seen.all, /이전 값/);
    assert.doesNotMatch(seen.all, any);
    // What is known of the next request stays.
    for (const [settings, line] of [[{}, `* ${name}는 3분 0초 ${BEGINS}`], [off, `* ${ASK}`], [held, key === 'codex' ? '예약 중단' : '예약 조회가 중단되었습니다. 지금 동기화하거나 다시 연결하세요']]) {
      assert.deepEqual((await page(failed, settings)).lines, ['* 마지막 값 · 16분 전', line, ...group]);
    }
    seen = await page(failed, {}, HOUR);
    assert.doesNotMatch(seen.all, /마지막 값|이전 값|%</);
    seen = await page({ observedAtMs: NOW + 16 * MINUTE });
    assert.deepEqual(classes(seen.bar, 'metric-val'), ['ok', 'danger']);
  }
});

const DELAYED = messages.errors.cleanupDelayed;
/** What to do about a program that is not where it was, or that was never chosen. */
const RELOCATE = '설정에서 [위치 재설정]을 누르세요.';
const PICK = '설정에서 [파일 선택]을 누르세요.';
const RECHECK = '설정에서 [위치 재설정]을 눌러 다시 확인하세요.';
const CLEARED = '예약 조회가 중단되었습니다. [지금 동기화]를 누르세요.';

/** Every state that a service, its queries and the settings can be in together, with what is true of it. */
function* everyState(key, claudeSource = 'statusline') {
  const isClaudeCli = key === 'claude' && claudeSource === 'cli';
  const isCli = key !== 'claude' || isClaudeCli;
  const at = NOW + 20 * MINUTE;
  const done = (ago) => at - ago;
  const queries = {
    rest: [{ phase: 'unchanged', completedAtMs: done(MINUTE) }, null],
    // An answer, or a look at the file, right now.
    done: [{ phase: 'updated', completedAtMs: done(1000) }, null],
    running: [{ phase: 'running', completedAtMs: done(MINUTE) }, null],
    // An error does not go away while it is tried again.
    retried: [{ phase: 'running', completedAtMs: done(MINUTE) }, 'missingCli'],
    failed: [{ phase: 'failed', completedAtMs: done(MINUTE) }, 'timeout'],
    missing: [{ phase: 'failed', completedAtMs: done(MINUTE) }, 'missingCli'],
    limited: [{ phase: 'limited', completedAtMs: done(MINUTE), retryAtMs: at + 4 * MINUTE, manualAtMs: at + 4 * MINUTE }, 'limited'],
    free: [{ phase: 'limited', completedAtMs: done(5 * MINUTE), retryAtMs: at }, 'limited'],
  };
  // No status line tells of a limit.
  if (!isCli) delete queries.limited;
  // The app tells of every CLI until when it rests, and when it is asked by itself.
  if (isCli) {
    Object.assign(queries, {
      rests: [{ phase: 'updated', completedAtMs: done(1000), manualAtMs: at + 64_000 }, null],
      // It is over when the app says so: before that it goes on, also if its time has come.
      over: [{ phase: 'updated', completedAtMs: done(66_000), manualAtMs: at - 500 }, null],
      waits: [{ phase: 'failed', completedAtMs: done(18_000), retryAtMs: at + 5 * MINUTE, manualAtMs: at + 47_000 }, 'unavailable'],
      waited: [{ phase: 'failed', completedAtMs: done(70_000) }, 'unavailable'],
      late: [{ phase: 'failed', completedAtMs: done(18_000), retryAtMs: at + 5 * MINUTE, manualAtMs: at + 47_000 }, 'timeout'],
      // The automatic refresh was turned on, and has to wait for the end of that.
      first: [{ phase: 'idle', completedAtMs: done(MINUTE), retryAtMs: at + 5000, manualAtMs: at + 5000 }, null],
      never: [{ phase: 'idle', completedAtMs: null }, null],
      // Windows does not run it, or its folder is not empty. Then that is over, or there is another file.
      environment: [{ phase: 'failed', completedAtMs: done(MINUTE) }, 'environmentUnsupported'],
      cleared: [{ phase: 'cleared', completedAtMs: null }, null],
      replaced: [{ phase: 'cleared', completedAtMs: done(70_000) }, null],
      // Its last run still has not ended, and maybe there was an unexpected program.
      delayed: [{ phase: 'cleanupDelayed', completedAtMs: null }, 'cleanupDelayed'],
      strayed: [{ phase: 'cleanupDelayed', completedAtMs: null }, 'unexpectedChild'],
    });
  }
  if (isClaudeCli) {
    Object.assign(queries, {
      blocked: [{ phase: 'failed', completedAtMs: null }, 'trafficRestricted'],
      strange: [{ phase: 'failed', completedAtMs: done(5 * MINUTE) }, 'unsupportedResponse'],
    });
  }
  const either = isCli ? [false, true] : [false];
  for (const [query, [sync, found]] of Object.entries(queries))
    for (const value of ['fresh', 'last', 'none'])
      for (const settingsState of ['ready', 'corrupt', 'unreadable', 'unsupported', 'unavailable'])
        for (const resumeRequired of [false, true])
          for (const held of either)
            for (const manual of either)
              for (const setup of isCli ? [undefined, 'discoverOnce', 'chooseRequired'] : [undefined]) {
                const isRunning = sync.phase === 'running';
                const isDelayed = sync.phase === 'cleanupDelayed';
                const isAllowed = settingsState === 'ready' && !resumeRequired;
                const isObstacle = isCli && ['missingCli', 'trafficRestricted', 'environmentUnsupported'].includes(found);
                const isBlocked = isObstacle || setup === 'chooseRequired';
                // The app says so of a location that has to be chosen, whatever a request has found.
                const missing = isDelayed ? 'cleanupDelayed' : 'missingCli';
                const errorCode = setup === 'chooseRequired' && !isObstacle ? missing : found;
                const isScheduled = isCli && isAllowed && !held && !manual && !setup && !isBlocked && !isDelayed;
                const svc = received(82, 92, {
                  status: errorCode ? 'error' : 'ok',
                  errorCode,
                  // The app tells no time of a next request that will not come.
                  sync: { ...sync, retryAtMs: isScheduled && !isRunning ? (sync.retryAtMs ?? at + 4 * MINUTE) : null },
                  observedAtMs: { fresh: at - 4 * MINUTE, last: at - 16 * MINUTE, none: null }[value],
                });
                if (value === 'none') Object.assign(svc, { fiveHour: null, weekly: null });
                const state = onlyOf(key, svc);
                Object.assign(state.settings, { settingsState, resumeRequired, claudeSource });
                Object.assign(state.settings, { retryRequiresUser: { [key]: held }, autoRefresh: { [key]: !manual }, cliSetup: { [key]: setup } });
                const waits = Boolean(sync.manualAtMs);
                yield {
                  name: [key, query, value, settingsState, resumeRequired && 'resume', held && 'held', manual && 'manual', setup, isClaudeCli && 'cli'].filter(Boolean).join(' '),
                  state,
                  at,
                  ...{ query, value, manual, setup, isClaudeCli, isBlocked, isRunning, isDelayed },
                  // What was off anyway has not stopped.
                  held: held && !manual,
                  isCli,
                  ...{ isAllowed, isScheduled, waits, errorCode, isError: errorCode !== null },
                  // Whether [sync now] would ask this service. On hold, that is what it is for.
                  canPress: settingsState === 'ready' && !isRunning && !isDelayed && !waits && !isBlocked,
                };
              }
}

test('nobody is told to press, or to wait for, what does nothing in any state', async () => {
  const [bar, popup] = [await load('bar', { getState: async () => payload() }), await load('popup', { getState: async () => payload() })];
  const problems = new Set();
  let states = 0;
  // What the app itself has found for the same states, by its menu and by what a click leads to.
  const table = read('../src-tauri/src/providers/mod.rs').match(/const EVERY_STATE[^=]*= \[([^;]*)\];/)[1];
  const apps = [...table.matchAll(/\("([a-z ]+)", (\d+), (\d+), (0x[\da-f_]+)\)/g)];
  const sums = [];
  for (const [key, source] of [...KEYS.map((key) => [key]), ['claude', 'cli']]) {
    let [own_states, offered, sum] = [0, 0, 0xcbf29ce484222325n];
    for (const it of everyState(key, source)) {
      states += 1;
      for (const app of [bar, popup]) {
        app.now = it.at;
        app.event(it.state);
      }
      // With what the settings say about the connection.
      const notice = popup.elements[`conn-notice-${key}`]?.textContent ?? '';
      const own = card(popup.html());
      const all = `${bar.html()}\n${popup.html()}\n${notice}`;
      const check = (holds, what) => holds || problems.add(`${what}: ${it.name}`);
      const said = (text) => count(own, text);
      const presses = /지금 동기화하거나|\[지금 동기화\]를 누르세요|지금 동기화를 눌러|지금 동기화로/;
      check(it.canPress || !presses.test(all), 'told to press');
      check(!blocked(popup.elements['btn-refresh']) || !presses.test(all), 'told to press a button that is off');
      check((it.isAllowed && !it.isClaudeCli) || !/새 값을 기다리는|한도 정보를 기다리고/.test(all), 'told to wait for Claude Code');
      check((it.isScheduled && !it.isRunning) || !all.includes(BEGINS), 'told when it goes on');
      check(!it.isBlocked || !/다시 조회할 수/.test(all.replaceAll(DELAYED, '')), 'told that a wait is all that is in the way');
      check(it.isClaudeCli || !/Claude는 /.test(all), 'told of the CLI of Claude');
      check(!/후 가능|후 지금|지금 동기화 가능|다음 예약|다음 자동 갱신|자동 갱신 꺼짐/.test(all), 'an old wording');
      const isOffered = !blocked(popup.elements['btn-refresh']);
      check(isOffered === it.canPress, 'the button and the rule differ');
      own_states += 1;
      offered += Number(isOffered);
      // FNV-1a.
      sum = BigInt.asUintN(64, (sum ^ BigInt(isOffered)) * 0x100000001b3n);
      // It is told that nobody knows how long this takes, on the card and next to the button.
      const tip = popup.elements['sync-tip'].textContent;
      check(tip.includes('이전 조회 종료 확인 중') === it.isDelayed, 'does not say that its end is awaited');
      if (it.isDelayed) {
        check(own.includes(messages.errors[it.errorCode]) && own.includes('조회 오류'), 'does not say why it is not asked');
        check(!/방금|초 뒤에|다시 시도하세요/.test(all) && !popup.elements['btn-refresh'].classList.contains('spinning'), 'told more than is known');
      }
      // What is in the way is told, and what to do about its place.
      if (it.isBlocked && !it.isRunning) {
        check(own.includes(messages.errors[it.errorCode]), 'does not say what is in the way');
        check(said(PICK) === Number(it.setup === 'chooseRequired'), 'does not say where to choose it');
        check(said(RELOCATE) === Number(it.errorCode === 'missingCli' && it.setup !== 'chooseRequired'), 'does not say where to look for it');
        const isKnown = it.errorCode === 'environmentUnsupported' && !it.setup;
        check(said(RECHECK) === Number(isKnown), 'does not say how to have it looked at again');
      } else {
        check(said(RECHECK) === 0, 'told to look for what is not in the way');
      }
      // Each thing once, in whichever words.
      const stopped = said('예약 중단') + said('예약 조회가 중단');
      const schedule = said('자동 갱신이 꺼져') + said(BEGINS) + stopped;
      check(stopped <= 1 && schedule <= 1, 'the schedule is told twice');
      for (const text of ['동기화 중…', '마지막 값', '분 전', '방금 갱신됨', '새로 받은 값 없음', '받은 값만 다시', AGAIN, BEGINS, '다시 시도하세요', '아직 조회하지']) {
        check(said(text) <= 1, `twice ${text}`);
      }
      const lines = [...own.matchAll(/<li[^>]*>([^<]*)</g)].map(([, line]) => line);
      check(new Set(lines).size === lines.length, 'a line twice');
      // What is true is still said.
      if (it.isCli) {
        const step = said('지금 동기화로');
        const wanted = it.canPress && (it.state.settings.resumeRequired || (it.setup === 'discoverOnce' && !it.held));
        check(step === Number(wanted), 'the step after damaged settings');
        if (it.state.settings.resumeRequired) continue;
        check(said('동기화 중…') === Number(it.isRunning), 'does not say that it is asked');
        check(stopped === Number(it.held && !it.isRunning), 'does not say that the schedule has stopped');
        // Both come at the same time: only one of them is told.
        const isFirst = it.query === 'first' && it.isScheduled;
        check(said(AGAIN) === Number(it.waits && !it.isBlocked && !isFirst), 'does not say until when');
        const mustAsk = it.canPress && it.manual && !it.setup;
        const isUnasked = ['never', 'cleared'].includes(it.query) && it.value === 'none';
        check(said(ASK) === Number(mustAsk && !isUnasked), 'does not say whom to ask');
        check(said(NEVER) === Number(mustAsk && isUnasked), 'does not say that nothing was asked');
        const isFreed = it.canPress && it.held && ['cleared', 'replaced'].includes(it.query);
        check(said(CLEARED) === Number(isFreed), 'does not say how the schedule goes on');
        check(said('[지금 동기화]를 누르세요.') === Number(mustAsk || isFreed), 'does not say what to press');
        check(count(bar.html(), `${NEVER}. [지금 동기화]를 누르세요.`) === Number(mustAsk && isUnasked), 'the bar says something else');
        // During a limit, and next to a last value that has to wait anyway, only the wait is told.
        const isTold = it.isScheduled && !it.isRunning && !['limited', 'free'].includes(it.query);
        const isLeftOut = it.waits && it.value === 'last' && !it.isError && !isFirst;
        check(said(BEGINS) === Number(isTold && !isLeftOut), 'does not say when it goes on');
        continue;
      }
      if (it.state.settings.resumeRequired) continue;
      const isLast = it.value === 'last';
      const isPlain = isLast && !it.isError;
      check(said('동기화 중…') === Number(it.isRunning), 'does not say that it is asked');
      check(schedule + said(AGAIN) === 0, 'told of a schedule');
      check(said(WAITING_FOR_NEXT) === Number(isPlain && !it.isRunning && it.isAllowed), 'the guide');
    }
    sums.push([source ? `${key} ${source}` : key, own_states, offered, sum]);
  }
  assert.deepEqual(sums, apps.map(([, name, all, on, sum]) => [name, Number(all), Number(on), BigInt(sum.replaceAll('_', ''))]));
  assert.equal(states, 210 + 2 * 20 * 360 + 22 * 360);
  const kinds = [...problems].reduce((all, problem) => {
    const [what] = problem.split(': ');
    return { ...all, [what]: [...(all[what] ?? []), problem.slice(what.length + 2)] };
  }, {});
  assert.deepEqual(Object.entries(kinds).map(([what, names]) => `${what}: ${names.length}, such as ${names[0]}`), []);
});

// --- The CLIs, and Claude through its own ---

const CLI_ON = { enabledServices: { claude: true }, claudeSource: 'cli', autoRefresh: { claude: false } };
const HELD = '예약 조회가 중단되었습니다. 지금 동기화하거나 다시 연결하세요';
const unasked = (changes = {}) =>
  service({
    status: 'idle',
    fiveHour: null,
    weekly: null,
    observedAtMs: null,
    windowAvailability: { fiveHour: 'unknown', weekly: 'unknown' },
    ...changes,
    sync: { phase: 'idle', completedAtMs: null, retryAtMs: null, ...changes.sync },
  });
/** What the pages show of a service that is asked through its CLI. */
const cliPages = async (svc, settings = {}, now = NOW, key = 'claude') => {
  const state = payload({ ...CLI_ON, enabledServices: { [key]: true }, ...settings, services: svc ? { [key]: svc } : {} });
  const app = await load('popup', { getState: async () => state }, now);
  const own = app.html().match(/<article[\s\S]*<\/article>/)?.[0] ?? '';
  return {
    app,
    card: own,
    bar: await render('bar', state, now),
    lines: [...own.matchAll(/<li[^>]*>([^<]*)</g)].map(([, text]) => text),
    notice: own.match(/notice-box error">([^<]*)</)?.[1] ?? null,
    tip: app.elements['sync-tip'].textContent,
    off: blocked(app.elements['btn-refresh']),
    told: app.elements[`conn-notice-${key}`].textContent,
  };
};

test('before the first run of a CLI nothing is made up', async () => {
  for (const [key, title] of [['claude', 'Claude'], ['codex', 'Codex'], ['antigravity', 'Antigravity']]) {
    const auto = { autoRefresh: { [key]: true } };
    const see = (svc, settings, now) => cliPages(svc, settings, now, key);
    let seen = await see(unasked());
    assert.deepEqual([seen.lines, seen.tip, seen.off], [[NEVER, '[지금 동기화]를 누르세요.'], '지금 동기화', false]);
    assert.match(seen.card, key === 'claude' ? /service-name">Claude · CLI 조회</ : new RegExp(`service-name">${title}<`));
    assert.equal(tooltip(seen.bar), `${title}: ${NEVER}. [지금 동기화]를 누르세요.`);
    assert.deepEqual(classes(seen.card, 'window-pct'), ['unknown', 'unknown']);
    assert.equal(count(seen.card, '>—<'), 2);
    assert.match(seen.bar, /offline-label">대기</);
    assert.doesNotMatch(seen.card + seen.bar, /\d%<|등록|기다리고|최근 수신|최근 관측|마지막 값/);
    // Turned on, it is asked at once: the app says so before it has begun.
    seen = await see(unasked({ status: 'loading', sync: { phase: 'running' } }), auto);
    assert.deepEqual([seen.lines, seen.tip, seen.off], [[], '동기화 중…', true]);
    assert.doesNotMatch(seen.bar, /아직 조회하지/);
    assert.match(seen.card, />동기화 중…</);
    // Or as soon as it can. The time is told once.
    seen = await see(unasked({ sync: { retryAtMs: NOW + 62_000, manualAtMs: NOW + 62_000 } }), auto);
    assert.deepEqual([seen.lines, seen.tip, seen.off], [[`${title}는 1분 2초 ${BEGINS}`], `지금 동기화\n${title}는 1분 2초 ${BEGINS}`, true]);
    // Connected again, but off: only until when.
    seen = await see(unasked({ sync: { manualAtMs: NOW + 62_000 } }));
    assert.deepEqual([seen.lines, seen.tip, seen.off], [[`${title}는 1분 2초 ${AGAIN}`], `지금 동기화\n${title}는 1분 2초 ${AGAIN}`, true]);
    assert.doesNotMatch(seen.bar, /아직 조회하지/);
    // What is in the way comes before all that.
    seen = await see(unasked({ status: 'error', errorCode: 'pathChanged', sync: { phase: 'failed' } }), { ...auto, retryRequiresUser: { [key]: true } });
    assert.deepEqual([seen.notice, seen.lines, seen.tip, seen.off], ['설치 위치를 다시 확인하세요', [RELOCATE, '예약 중단', '관측 없음'], `지금 동기화\n${title}: 설치 위치를 다시 확인하세요`, true]);
    // With the schedule off as well, nobody is told to press what is off.
    const lost = service({ status: 'error', errorCode: 'pathChanged', fiveHour: null, weekly: null, observedAtMs: NOW, sync: { phase: 'failed', completedAtMs: NOW, retryAtMs: null } });
    seen = await see(lost, { retryRequiresUser: { [key]: true } }, NOW + 70_000);
    assert.deepEqual([seen.notice, seen.lines.slice(0, 1), seen.off], ['설치 위치를 다시 확인하세요', [RELOCATE], true]);
    assert.doesNotMatch(seen.card + seen.bar + seen.tip, /\[지금 동기화\]|지금 동기화하거나/);
    // The place has to be chosen, also before the queries are resumed.
    for (const resumeRequired of [false, true]) {
      seen = await see(unasked({ status: 'error', errorCode: 'missingCli', sync: { phase: 'failed' } }), { cliSetup: { [key]: 'chooseRequired' }, resumeRequired });
      assert.deepEqual([seen.notice, seen.lines[0], seen.off], [messages.errors.missingCli, PICK, true]);
      assert.doesNotMatch(seen.card + seen.bar + seen.tip, /\[지금 동기화\]|지금 동기화하거나|지금 동기화로|동기화 필요/);
    }
    // An error or the end of a value is not the start.
    for (const svc of [
      service({ status: 'error', errorCode: 'timeout', fiveHour: null, weekly: null, observedAtMs: null, sync: { phase: 'failed', completedAtMs: NOW, retryAtMs: null } }),
      received(82, 81),
    ]) {
      seen = await see(svc, {}, NOW + 2 * HOUR);
      assert.doesNotMatch(seen.card + seen.bar, /아직 조회하지/);
      assert.ok(seen.lines.includes(ASK));
    }
  }
});

test('the CLI of Claude tells what can be done now, or why nothing can', async () => {
  const auto = { autoRefresh: { claude: true } };
  const rest = (manualAtMs, retryAtMs = null) => received(12, 34, { sync: { phase: 'updated', completedAtMs: NOW - 10_000, retryAtMs, manualAtMs } });
  const due = NOW + 290_000;
  const waiting = rest(NOW + 55_000);
  const free = rest(null);
  const wait = `Claude는 55초 ${AGAIN}`;
  const at = (lines) => lines.filter((line) => !line.startsWith('최근 관측'));
  const see = async (...args) => {
    const seen = await cliPages(...args);
    return [at(seen.lines), seen.tip, seen.off];
  };
  assert.deepEqual(await see(waiting), [[wait], `지금 동기화\n${wait}`, true]);
  assert.deepEqual(await see(rest(NOW + 55_000, due), auto), [[wait, `Claude는 4분 50초 ${BEGINS}`], `지금 동기화\n${wait}`, true]);
  assert.deepEqual(await see(free), [[ASK], '지금 동기화', false]);
  assert.deepEqual(await see(rest(null, due), auto), [[`Claude는 4분 50초 ${BEGINS}`], '지금 동기화', false]);
  // It is the app that knows when it is over: the clock of the page may have been set meanwhile.
  const last = `Claude는 1초 ${AGAIN}`;
  for (const ago of [54_001, 54_999, 55_000, 55_500, 10 * MINUTE]) {
    assert.deepEqual(await see(waiting, {}, NOW + ago), [[last], `지금 동기화\n${last}`, true], ago);
  }
  assert.deepEqual(await see(free, {}, NOW + 55_000), [[ASK], '지금 동기화', false]);
  // The success is told as for the others, although it rests now.
  const done = received(12, 34, { sync: { phase: 'unchanged', completedAtMs: NOW, retryAtMs: NOW + 5 * MINUTE, manualAtMs: NOW + 65_000 } });
  assert.deepEqual((await see(done, auto))[0], [`Claude는 1분 5초 ${AGAIN}`, '방금 갱신됨', `Claude는 5분 0초 ${BEGINS}`]);
  // The automatic refresh was turned on after a failure: as after an answer.
  const again = `Claude는 5초 ${BEGINS}`;
  for (const errorCode of [null, 'noData']) {
    const svc = received(12, 34, { errorCode, status: errorCode ? 'error' : 'ok', sync: { phase: 'idle', completedAtMs: NOW - MINUTE, retryAtMs: NOW + 5000, manualAtMs: NOW + 5000 } });
    assert.deepEqual(await see(svc, auto), [[again], `지금 동기화\n${again}`, true], errorCode);
  }

  const failed = (errorCode, sync = {}) =>
    service({ status: 'error', errorCode, fiveHour: null, weekly: null, observedAtMs: null, sync: { phase: 'failed', completedAtMs: NOW - MINUTE, retryAtMs: null, ...sync } });
  const held = { ...auto, retryRequiresUser: { claude: true } };
  const none = '관측 없음';
  const version = '확인된 Claude Code 버전은 2.1.358입니다. 상태줄 방식을 이용하세요';
  for (const code of ['missingCli', 'pathChanged', 'environmentUnsupported', 'unsupported', 'trafficRestricted']) {
    const text = messages.errors[code];
    for (const settings of [{}, auto, held]) {
      // Also while a run rests: then nobody is told when it could go on.
      for (const manualAtMs of [null, NOW + MINUTE]) {
        const seen = await cliPages(failed(code, { manualAtMs }), settings);
        const isPlace = ['missingCli', 'pathChanged'].includes(code);
        const lines = [isPlace && RELOCATE, code === 'environmentUnsupported' && RECHECK, code === 'unsupported' && version, settings === held && '예약 중단', none].filter(Boolean);
        assert.deepEqual([seen.notice, seen.lines, seen.tip, seen.off], [text, lines, `지금 동기화\nClaude: ${text}`, true], code);
        assert.equal(seen.told, [text, settings === held && '예약 중단'].filter(Boolean).join('\n'));
      }
    }
  }
  for (const [code, help] of [
    ['unsupportedResponse', '계정 조건 때문에 응답에 한도 정보가 없을 수도 있습니다.'],
    ['limitsUnavailable'],
    ['invalidData'],
    ['authRequired'],
  ]) {
    let seen = await cliPages(failed(code), held);
    assert.deepEqual([seen.notice, seen.lines], [messages.errors[code], [help, HELD, none].filter(Boolean)], code);
    // Nothing has stopped if it was off anyway.
    seen = await cliPages(failed(code), { retryRequiresUser: { claude: true } });
    assert.deepEqual(seen.lines, [help, ASK, none].filter(Boolean), code);
    seen = await cliPages(failed(code, { manualAtMs: NOW + MINUTE }), held);
    assert.deepEqual(seen.lines, [`Claude는 1분 0초 ${AGAIN}`, help, '예약 중단', none].filter(Boolean), code);
  }
  const limited = failed('limited', { phase: 'limited', retryAtMs: NOW + 635_000, manualAtMs: NOW + 635_000 });
  let seen = await cliPages(limited, auto);
  assert.deepEqual([seen.notice, seen.lines], [messages.errors.limited, [`Claude는 10분 35초 ${AGAIN}`, none]]);
  assert.equal(seen.tip, `지금 동기화\nClaude는 10분 35초 ${AGAIN}`);

  // After damaged settings.
  const resume = '지금 동기화로 조회를 재개하세요';
  const find = '지금 동기화로 설치 위치를 확인하세요';
  for (const [settings, svc, text] of [
    [{ resumeRequired: true }, unasked(), resume],
    [{ resumeRequired: true, cliSetup: { claude: 'discoverOnce' } }, unasked(), find],
    [{ cliSetup: { claude: 'discoverOnce' } }, free, find],
  ]) {
    seen = await cliPages(svc, settings);
    assert.deepEqual([at(seen.lines), seen.off], [[text], false]);
  }
  seen = await cliPages(unasked({ status: 'error', errorCode: 'missingCli' }), { cliSetup: { claude: 'chooseRequired' } });
  assert.deepEqual([seen.lines, seen.off, seen.told], [[PICK, none], true, messages.errors.missingCli]);
});

test('the reason of Claude stays while others can be asked, and a hidden one leads to the settings', async () => {
  const lost = service({ status: 'error', errorCode: 'pathChanged', fiveHour: null, weekly: null, observedAtMs: null, sync: { phase: 'failed', completedAtMs: null, retryAtMs: null } });
  const rests = received(1, 2, { sync: { phase: 'updated', completedAtMs: NOW, retryAtMs: null, manualAtMs: NOW + 65_000 } });
  const wait = `Claude는 1분 5초 ${AGAIN}`;
  const at = async (settings, services, hiddenSync) => {
    const state = payload({ ...CLI_ON, ...settings, services });
    state.snapshot.hiddenSync = hiddenSync;
    const app = await load('popup', { getState: async () => state });
    return [app.elements['sync-tip'].textContent, blocked(app.elements['btn-refresh']), app.elements['conn-notice-claude'].textContent];
  };
  const two = { enabledServices: { claude: true, codex: true } };
  const path = messages.errors.pathChanged;
  assert.deepEqual(await at(two, { claude: lost, codex: service() }), [`지금 동기화\nClaude: ${path}`, false, path]);
  assert.deepEqual(await at(two, { claude: rests, codex: service() }), [`지금 동기화\n${wait}`, false, '']);
  const hidden = { ...two, showServices: { ...flags(true), claude: false }, autoRefresh: { claude: true } };
  const held = { ...hidden, retryRequiresUser: { claude: true } };
  const check = '지금 동기화\n설정에서 연결을 확인하세요';
  // Nothing hidden can be asked. What it is stays with the app.
  assert.deepEqual(await at({ ...held, enabledServices: { claude: true } }, {}), [check, true, '예약 중단']);
  assert.deepEqual(await at({ ...held, enabledServices: { claude: true } }, {}, { state: 'possible' }), ['지금 동기화', false, HELD]);
  // Two are hidden, and one of them can be asked: which one is not known.
  const all = { ...held, showServices: flags(false) };
  assert.deepEqual(await at(all, {}, { state: 'possible' }), ['지금 동기화', false, '예약 중단']);
  assert.deepEqual(await at(hidden, { codex: service() }), ['지금 동기화', false, '']);
  // As long as the app says that a hidden one waits, it does.
  const over = { state: 'waitUntil', atMs: NOW - 500 };
  const alone = { ...hidden, enabledServices: { claude: true } };
  assert.deepEqual(await at(alone, {}, over), [`지금 동기화\n1초 ${AGAIN}`, true, '']);
  assert.deepEqual(await at({ ...alone, enabledServices: { codex: true }, showServices: flags(false) }, {}, over), [`지금 동기화\n1초 ${AGAIN}`, true, '']);
});

test('what is in the way of Claude stays on the page until the app says that it is gone', async () => {
  const at = NOW + 20 * MINUTE;
  let steps = 0;
  for (const code of ['missingCli', 'pathChanged', 'environmentUnsupported', 'unsupported', 'trafficRestricted'])
    for (const isLast of [false, true])
      for (const auto of [false, true])
        for (const held of [false, true])
          for (const rests of [false, true])
            for (const setup of [undefined, 'discoverOnce', 'chooseRequired']) {
              const sync = { completedAtMs: at - MINUTE, retryAtMs: null, manualAtMs: rests ? at + 5000 : null };
              const state = (errorCode, phase) => {
                const svc = received(82, 92, { status: errorCode ? 'error' : 'ok', errorCode, sync: { phase, ...sync }, observedAtMs: at - (isLast ? 16 : 4) * MINUTE });
                return payload({ ...CLI_ON, autoRefresh: { claude: auto }, retryRequiresUser: { claude: held }, cliSetup: { claude: setup }, services: { claude: svc } });
              };
              const app = await load('popup', { getState: async () => state(code, 'failed') }, at);
              const button = app.elements['btn-refresh'];
              const seen = () => [card(app.html()), blocked(button), app.elements['sync-tip'].textContent, app.elements['conn-notice-claude'].textContent];
              const name = [code, isLast, auto, held, rests, setup].join(' ');
              const first = seen();
              const told = /지금 동기화하거나|\[지금 동기화\]를|지금 동기화로|다시 조회할 수|자동으로 갱신|기다리는 중/;
              const check = (when) => {
                assert.ok(button.getAttribute('aria-disabled') === 'true' && !told.test(seen().join()), `${name}, ${when}`);
                assert.ok(first[0].includes(messages.errors[code]), name);
                button.fire('click');
                steps += 1;
              };
              check('found');
              // Looked at again, and the reason is still there: nothing changes.
              for (let i = 0; i < 3; i += 1) app.event(state(code, 'failed'));
              assert.deepEqual(seen(), first, name);
              check('looked at again');
              assert.deepEqual(app.sent, [], name);
              // Gone. The button and what is said about it change together.
              app.event(state(null, 'idle'));
              const canPress = !rests && setup !== 'chooseRequired';
              assert.equal(blocked(button), !canPress, name);
              assert.ok(!seen()[0].includes(messages.errors[code]), name);
              if (!canPress) assert.doesNotMatch(seen().join(), /지금 동기화하거나|\[지금 동기화\]를|지금 동기화로/, name);
            }
  assert.equal(steps, 5 * 48 * 2);
});

test('when the time of a wait is up and the app has not said so, the page asks the app once', async () => {
  const ends = NOW + 3000;
  const shown = payload({ ...CLI_ON, services: { claude: unasked({ sync: { manualAtMs: ends } }) } });
  const hidden = payload({ ...CLI_ON, services: {}, showServices: { claude: false } });
  hidden.snapshot.hiddenSync = { state: 'waitUntil', atMs: ends };
  const codex = payload({ enabledServices: { codex: true }, services: { codex: service({ sync: { phase: 'updated', completedAtMs: NOW, retryAtMs: null, manualAtMs: ends } }) } });
  for (const [name, state] of [['shown', shown], ['hidden', hidden], ['codex', codex]]) {
    let asked = 0;
    let answer = Promise.resolve(state);
    const app = await load('popup', { getState: () => ((asked += 1), answer) });
    const button = app.elements['btn-refresh'];
    const tick = async (at) => { app.now = at; app.ticks[0].run(); await settled(); };
    asked = 0;
    for (const at of [NOW, NOW + 1000, ends - 1]) await tick(at);
    assert.deepEqual([asked, blocked(button)], [0, true], `${name}: not before`);
    // The time is up. It takes the app a while to answer.
    const late = later();
    answer = late.promise;
    for (const at of [ends, ends + 1000, ends + 9000]) {
      await tick(at);
      assert.deepEqual([asked, blocked(button)], [1, true], `${name}: once, and off until the answer`);
    }
    const free = structuredClone(state);
    if (name === 'hidden') free.snapshot.hiddenSync = { state: 'ready', atMs: null };
    else Object.assign(Object.values(free.snapshot.services)[0].sync, { retryAtMs: null, manualAtMs: null });
    await late.come(free);
    assert.equal(blocked(button), false, `${name}: the app has said so`);
    await tick(ends + 10_000);
    assert.equal(asked, 1, name);
  }
});

test('an app that does not answer about the end of a wait is not asked again and again', async () => {
  const ends = NOW + 3000;
  const state = (manualAtMs) => payload({ ...CLI_ON, services: { claude: unasked({ sync: { manualAtMs } }) } });
  let asked = 0;
  let answer = async () => state(ends);
  const app = await load('popup', { getState: () => ((asked += 1), answer()) });
  const button = app.elements['btn-refresh'];
  const tick = async (at) => { app.now = at; app.ticks[0].run(); await settled(); };
  asked = 0;
  answer = async () => { throw new Error('gone'); };
  for (let at = ends; at < ends + 60_000; at += 1000) await tick(at);
  assert.deepEqual([asked, blocked(button)], [1, true]);
  // The regular news of the app still ends it.
  app.event(state(null));
  assert.equal(blocked(button), false);
  // The next wait is another one. If the app says that it takes longer, that is the new end.
  app.event(state(ends + 100_000));
  answer = async () => state(ends + 105_000);
  for (const [at, times] of [[ends + 99_999, 1], [ends + 100_000, 2], [ends + 101_000, 2], [ends + 104_999, 2], [ends + 105_000, 3], [ends + 106_000, 3]]) {
    await tick(at);
    assert.deepEqual([asked, blocked(button)], [times, true], `${at - ends}`);
  }
});

test('the waits of several services end one after the other, and the app is asked once about each', async () => {
  const rests = (ends) => service({ sync: { phase: 'updated', completedAtMs: NOW, retryAtMs: null, manualAtMs: ends } });
  const claude = unasked({ sync: { manualAtMs: NOW + 5000 } });
  const state = payload({ ...CLI_ON, enabledServices: flags(true), services: { claude, codex: rests(NOW + 3000), antigravity: rests(NOW + 5000) } });
  let asked = 0;
  const app = await load('popup', { getState: async () => ((asked += 1), state) });
  asked = 0;
  // An app that says nothing new is not asked again. Two that end together are one question.
  for (const [ms, times] of [[2999, 0], [3000, 1], [4000, 1], [4999, 1], [5000, 2], [6000, 2], [60_000, 2]]) {
    app.now = NOW + ms;
    app.ticks[0].run();
    await settled();
    assert.deepEqual([asked, blocked(app.elements['btn-refresh'])], [times, true], `${ms}`);
  }
  assert.equal(app.elements['sync-tip'].textContent, ['지금 동기화', ...['Claude', 'Codex', 'Antigravity'].map((name) => `${name}는 1초 ${AGAIN}`)].join('\n'));
  // The one that is free can be asked, and the others say that they are left out.
  app.now = NOW + 3500;
  const next = structuredClone(state);
  next.snapshot.services.codex.sync.manualAtMs = null;
  app.event(next);
  assert.deepEqual([app.elements['sync-tip'].textContent, blocked(app.elements['btn-refresh'])], [`지금 동기화\nClaude는 2초 ${AGAIN}\nAntigravity는 2초 ${AGAIN}`, false]);
});

test('Claude by its status line never waits, and the others wait after every answer', async () => {
  for (const key of KEYS) {
    const sync = { phase: 'updated', completedAtMs: NOW, retryAtMs: null, manualAtMs: key === 'claude' ? null : NOW + 65_000 };
    const state = payload({ enabledServices: { [key]: true }, services: { [key]: service({ sync }) } });
    const app = await load('popup', { getState: async () => state });
    assert.equal(blocked(app.elements['btn-refresh']), key !== 'claude');
    const lines = [...card(app.html()).matchAll(/<li[^>]*>([^<]*)</g)].map(([, text]) => text);
    const wait = `${key === 'codex' ? 'Codex' : 'Antigravity'}는 1분 5초 ${AGAIN}`;
    assert.deepEqual(lines.slice(0, 2), key === 'claude' ? ['방금 갱신됨', lines[1]] : [wait, '방금 갱신됨']);
    assert.equal(lines.join().includes(AGAIN), key !== 'claude');
  }
});

test('what is said of the CLI of Claude is not said of the others', async () => {
  const cards = async (services) => {
    const state = payload({ ...CLI_ON, enabledServices: Object.fromEntries(Object.keys(services).map((key) => [key, true])), services });
    const [bar, popup] = await both(state);
    return [popup, bar].map((html) => html.split(/(?=<article|<div class="svc-seg)|(?<=<\/article>)/).filter((part) => /Codex|Antigravity/.test(part)));
  };
  const others = { codex: service(), antigravity: service() };
  const alone = await cards(others);
  assert.deepEqual(alone.map((parts) => parts.length), [2, 2]);
  const failed = (errorCode) => unasked({ status: 'error', errorCode, sync: { phase: 'failed', completedAtMs: NOW } });
  const waits = unasked({ sync: { manualAtMs: NOW + MINUTE } });
  for (const claude of [unasked(), waits, unasked({ sync: { phase: 'running' } }), failed('unsupported'), failed('unsupportedResponse')]) {
    assert.deepEqual(await cards({ claude, ...others }), alone);
  }
});

test('the source of Claude is changed only after it was confirmed, and says what it means', async () => {
  const state = (settings) => payload({ enabledServices: { claude: true }, services: { claude: received() }, ...settings });
  const app = await load('popup', { getState: async () => state({}) });
  const el = (id) => app.elements[id];
  const shown = (id) => !el(id).classList.contains('hidden');
  const pick = (source) => {
    el('opt-source-claude').value = source;
    el('opt-source-claude').fire('change');
  };
  const sent = () => JSON.parse(JSON.stringify(app.sent.splice(0)));
  const parts = ['source-cli-claude', 'conn-refresh-claude', 'source-policy-claude', 'conn-text-cli', 'conn-go-pick-claude'];
  assert.equal(el('opt-source-claude').value, 'statusline');
  assert.ok(!parts.some(shown) && shown('conn-text-statusline') && !shown('switch-panel-claude'));

  // Asked, and cancelled: nothing has changed.
  pick('cli');
  assert.ok(shown('switch-panel-claude'));
  assert.match(el('switch-text-claude').textContent, /^CLI 조회에서는 상태줄 수치 파일을 읽지 않습니다\. .*원래 설정으로 되돌리는 방법을 확인하세요\.$/);
  app.event(state({}));
  assert.equal(el('opt-source-claude').value, 'cli', 'the question stays open');
  el('switch-cancel-claude').fire('click');
  assert.deepEqual([sent(), el('opt-source-claude').value, shown('switch-panel-claude')], [[], 'statusline', false]);
  pick('cli');
  el('btn-back').fire('click');
  assert.deepEqual([sent(), shown('switch-panel-claude')], [[], false], 'leaving the settings cancels it too');
  // Confirmed. It is the app that says what has become of it.
  pick('cli');
  el('switch-go-claude').fire('click');
  assert.deepEqual([sent(), shown('switch-panel-claude')], [[{ claudeSource: 'cli' }], false]);
  app.event(state({ saveWarning: ['switchSessionOnly'], enabledServices: flags(false), services: {} }));
  assert.equal(el('opt-source-claude').value, 'statusline');

  // Not connected: nothing ends, so nothing is asked.
  pick('cli');
  assert.deepEqual([sent(), shown('switch-panel-claude')], [[{ claudeSource: 'cli' }], false]);
  app.event(state({ claudeSource: 'cli', enabledServices: flags(false), services: {} }));
  assert.ok(parts.every(shown) && !shown('conn-text-statusline'));
  assert.deepEqual([el('opt-auto-refresh-claude').disabled, el('opt-interval-claude').disabled], [true, true]);
  assert.ok(['title', 'text', 'end'].every((part) => el(`conn-guide-${part}`).textContent === ''));
  assert.deepEqual([shown('conn-pick-claude'), shown('conn-reset-claude')], [false, false]);
  // Connected: off, and the interval with it.
  app.event(state({ ...CLI_ON }));
  assert.deepEqual([shown('conn-pick-claude'), shown('conn-reset-claude')], [true, true]);
  assert.deepEqual([el('opt-auto-refresh-claude').checked, el('opt-auto-refresh-claude').disabled, el('opt-interval-claude').disabled], [false, false, true]);
  el('opt-auto-refresh-claude').checked = true;
  el('opt-auto-refresh-claude').fire('change');
  assert.deepEqual(sent(), [{ autoRefresh: { claude: true } }]);
  app.event(state({ ...CLI_ON, autoRefresh: { claude: true }, refreshIntervalSec: { claude: 600 } }));
  assert.deepEqual([el('opt-auto-refresh-claude').checked, el('opt-interval-claude').disabled, el('opt-interval-claude').value], [true, false, '600']);
  // Back again: the same question without what is only about the status line.
  pick('statusline');
  assert.deepEqual([shown('switch-panel-claude'), el('switch-text-claude').textContent], [true, '']);
  el('switch-go-claude').fire('click');
  assert.deepEqual(sent(), [{ claudeSource: 'statusline' }]);

  const rows = el('connection-rows').innerHTML;
  const options = (id) => [...rows.split(`id="${id}"`)[1].split('</select>')[0].matchAll(/value="(\w+)">([^<]+)/g)].map(([, value, label]) => `${value} ${label}`);
  assert.deepEqual(options('opt-source-claude'), ['statusline 상태줄(기본)', 'cli CLI 조회']);
  assert.deepEqual(options('opt-interval-claude'), ['90 90초', '180 3분', '300 5분 (기본)', '600 10분']);
  for (const text of [
    '터미널에서는 상태줄을 쓸 수 있습니다. 채팅만 사용한다면 CLI 조회를 선택하세요.',
    '설치한 Claude Code로 한도를 확인합니다. 조회할 때마다 설정 파일과 백업이 바뀔 수 있습니다. 다른 세션과 동시에 저장할 때의 안전성은 확인되지 않았습니다.',
    '외부 앱이 Claude Code를 주기적으로 실행해도 되는지는 공식 문서에 분명히 나와 있지 않습니다. Anthropic에 허용 여부를 확인받지 않았습니다.',
    '기존 연결을 끕니다. 변경한 뒤 다시 연결하세요.',
  ]) assert.equal(count(rows, text), 1, text);
  // Right below the switch, and not in anything that could be closed.
  assert.match(rows, /id="opt-interval-claude"[\s\S]*?<\/select>\s*<\/div>\s*<p id="source-policy-claude" class="setting-help">/);
  assert.doesNotMatch(rows, /<details/);
});

test('connecting the CLI of Claude turns nothing on, and a newer version is told', async () => {
  const calls = [];
  const answers = [];
  const app = await load('popup', {
    getState: async () => payload({ claudeSource: 'cli', enabledServices: flags(false) }),
    connectService: async (...args) => (calls.push(args), answers.shift()),
    relocateCli: async (...args) => (calls.push(args), answers.shift()),
  });
  const act = async (id, answer) => {
    answers.push(answer);
    app.elements[id].fire('click');
    await settled();
    return [JSON.parse(JSON.stringify(calls.pop())), app.elements['conn-notice-claude'].textContent];
  };
  assert.deepEqual(await act('conn-go-claude', { ok: true, notice: null }), [['claude', false], '']);
  const newer = '이 Claude Code 버전에서는 동작을 확인하지 않았습니다. 확인된 버전은 2.1.358입니다.';
  assert.deepEqual(await act('conn-go-pick-claude', { ok: true, notice: 'newerVersion' }), [['claude', true], newer]);
  assert.deepEqual(await act('conn-reset-claude', { ok: false, notice: 'missingCli' }), [['claude', false], '도구를 찾을 수 없습니다']);
  assert.deepEqual(await act('conn-pick-claude', { ok: true, notice: null }), [['claude', true], '']);
  assert.doesNotMatch(app.elements['connection-rows'].innerHTML, /conn-auto-claude/);
});

test('a connection that is hidden and stopped is not said to be free while all hidden ones wait', async () => {
  const held = '예약 조회가 중단되었습니다. 지금 동기화하거나 다시 연결하세요';
  for (const [hiddenSync, text] of [
    // None of the hidden ones can be asked, and this is the only one.
    [null, '예약 중단'],
    [{ state: 'possible' }, held],
    [{ state: 'running' }, '예약 중단'],
    [{ state: 'waitUntil', atMs: NOW + 1 }, '예약 중단'],
    [{ state: 'waitUntil', atMs: NOW }, '예약 중단'],
  ]) {
    const state = payload({ enabledServices: { codex: true }, showServices: { codex: false }, autoRefresh: { codex: true }, retryRequiresUser: { codex: true } });
    state.snapshot.hiddenSync = hiddenSync;
    const app = await load('popup', { getState: async () => state });
    assert.equal(app.elements['conn-notice-codex'].textContent, text, JSON.stringify(hiddenSync));
  }
});

test('what is said about Claude has an order, and nothing is said twice', async () => {
  const late = NOW + 6 * MINUTE;
  const page = async (changes, settings, now = late) => {
    const state = only(received(82, 95, changes));
    Object.assign(state.settings, settings);
    const [bar, popup] = await both(state, now);
    return { bar, card: popup.match(/<article[\s\S]*<\/article>/)?.[0] ?? '', all: bar + popup };
  };
  const failed = { status: 'error', errorCode: 'unavailable', sync: { phase: 'failed', completedAtMs: NOW, retryAtMs: null } };
  // An error goes first, and the last value is told below it.
  let seen = await page(failed);
  assert.deepEqual(classes(seen.card, 'status-tag'), ['error']);
  assert.match(seen.card, /notice-box error">잠시 후 다시 시도하세요<[\s\S]*<li class="last">마지막 값 · 6분 전<\/li>/);
  assert.deepEqual(classes(seen.card, 'window-pct'), ['last', 'last']);
  assert.doesNotMatch(seen.all, /이전 값|기다리는 중|최근 수신/);
  assert.equal(count(seen.card, '분 전'), 1);
  assert.match(tooltip(seen.bar), /^Claude \(잠시 후 다시 시도하세요\) \|.*\| 마지막 값 · 6분 전$/);
  // Before that, as for the others.
  seen = await page(failed, {}, NOW + 5 * MINUTE);
  assert.match(seen.card, /잠시 후 다시 시도하세요 · 이전 값</);
  assert.match(seen.bar, /svc-age">이전 값</);
  assert.doesNotMatch(seen.all, /마지막 값/);
  // And after its end only the error is left.
  seen = await page(failed, {}, NOW + HOUR);
  assert.match(seen.card, /notice-box error">잠시 후 다시 시도하세요</);
  assert.doesNotMatch(seen.all, /마지막 값|이전 값|%</);
  // On hold, hidden and not connected there are no values.
  for (const settings of [{ resumeRequired: true }, { showServices: { claude: false } }, { enabledServices: flags(false) }]) {
    seen = await page({}, settings);
    assert.doesNotMatch(seen.all, /마지막 값|분 전|%<|기다리는 중/);
  }
  // While the file is read again, only that.
  seen = await page({ sync: { phase: 'running', completedAtMs: NOW, retryAtMs: null } });
  assert.match(seen.card, /<ul class="card-lines"><li>동기화 중…<\/li><\/ul>/);
  // Right after a look that has found nothing new, or a value that was old already.
  for (const phase of ['updated', 'unchanged']) {
    seen = await page({ sync: { phase, completedAtMs: late, retryAtMs: null } });
    assert.match(seen.card, new RegExp(`<ul class="card-lines"><li class="last">${WAITING_FOR_NEXT}</li></ul>`));
  }
  // Received before, but over: this is not the start.
  seen = await page({ status: 'idle', fiveHour: null, weekly: null }, {}, NOW + 2 * HOUR);
  assert.match(seen.card, />대기<[\s\S]*새로 받은 값 없음/);
  assert.doesNotMatch(seen.all, /마지막 값|등록이 필요|기다리/);
  // Received in the future, for a clock that was set back.
  seen = await page({}, {}, NOW - 1);
  assert.doesNotMatch(seen.all, /마지막 값|%</);
});

test('a value from the future is not told anywhere, until its time has come', async () => {
  const observed = NOW - MINUTE / 2;
  for (const key of KEYS) {
    const other = KEYS[(KEYS.indexOf(key) + 1) % 3];
    const seen = key === 'claude' ? '최근 수신' : '최근 관측';
    for (const phase of ['updated', 'unchanged']) {
      const own = received(82, 81, { observedAtMs: observed, sync: { phase, completedAtMs: observed + 1000, retryAtMs: null } });
      const alone = { [key]: own };
      const mixed = { ...alone, [other]: received(10, 20, { observedAtMs: NOW - 3 * MINUTE }) };
      for (const [page, services, header] of [['bar', alone], ['bar', mixed], ['popup', alone, '관측 없음'], ['popup', mixed, '2분 전']]) {
        // One minute back, or only just behind the time of the value.
        for (const now of [NOW - MINUTE, observed - 1]) {
          const enabledServices = Object.fromEntries(Object.keys(services).map((name) => [name, true]));
          const app = await load(page, { getState: async () => payload({ enabledServices, services }) });
          const before = app.html();
          assert.match(before, new RegExp(seen));
          assert.match(before, />82%</);
          const segment = (html) => html.split(page === 'bar' ? '<div class="svc-seg"' : '<article').find((part) => part.includes(`"service-icon ${key}"`) || part.includes(`svc-badge ${key}`)).split('</article>')[0];
          // Only the clock of the page has changed: the app has not sent anything since.
          app.now = now;
          app.ticks[0].run();
          const html = segment(app.html());
          assert.doesNotMatch(html, /최근 수신|최근 관측|분 전|%|방금 갱신됨|새로 받은 값 없음|마지막 값|기다리는 중/, `${page} ${key}`);
          assert.match(html, /대기/);
          assert.match(html, /관측 없음/);
          assert.doesNotMatch(app.html(), /방금 업데이트|상태줄 등록이 필요/);
          if (services === mixed) assert.match(app.html(), />10%</);
          if (header) assert.ok(app.html().includes(`${header} · 사용 % 기준`), header);
          app.now = NOW;
          app.ticks[0].run();
          assert.equal(app.html(), before, 'and back');
        }
      }
    }
  }
});

test('what has just happened is told for five seconds after it, never before', async () => {
  for (const key of KEYS) {
    const at = async (ago, observedAgo = 1000) => {
      const sync = { phase: 'updated', completedAtMs: NOW - ago, retryAtMs: null };
      return count(await render('popup', onlyOf(key, received(82, 81, { observedAtMs: NOW - observedAgo, sync }))), '방금 갱신됨');
    };
    assert.deepEqual([await at(-1), await at(0), await at(4999), await at(5000)], [0, 1, 1, 0]);
    assert.equal(await at(0, -1), 0, 'the value is from the future');
    const header = async (ago) => count(await render('popup', onlyOf(key, received(82, 81, { observedAtMs: NOW - ago }))), '방금 업데이트');
    assert.deepEqual([await header(-1), await header(0), await header(9999), await header(10_000)], [0, 1, 1, 0]);
  }
});

test('the gray of a last value is the one of the design and can be read', () => {
  const css = read('../frontend/theme.css');
  const all = (name) => [...css.matchAll(new RegExp(`--last-${name}: ([^;]+);`, 'g'))].map(([, color]) => color);
  assert.deepEqual(all('text'), ['#b4bdcc', '#b4bdcc', '#555e6d', 'CanvasText']);
  assert.deepEqual(all('fill'), ['#969fb1', '#969fb1', '#727c8e', 'CanvasText']);
  assert.deepEqual(all('badge'), ['#34394a', '#e2ebfa', 'Canvas']);
  const luminance = (hex) => {
    const [r, g, b] = hex.match(/[0-9a-f]{2}/g).map((part) => {
      const share = parseInt(part, 16) / 255;
      return share <= 0.04045 ? share / 12.92 : ((share + 0.055) / 1.055) ** 2.4;
    });
    return 0.2126 * r + 0.7152 * g + 0.0722 * b;
  };
  const contrast = (...colors) => {
    const [dark, light] = colors.map(luminance).sort((a, b) => a - b);
    return (light + 0.05) / (dark + 0.05);
  };
  for (const [text, ground, least] of [
    ['#b4bdcc', '#34394a', 4.5],
    ['#b4bdcc', '#363636', 4.5],
    ['#969fb1', '#4f4f4f', 3],
    ['#555e6d', '#e2ebfa', 4.5],
    ['#727c8e', '#e2ebfa', 3],
  ]) assert.ok(contrast(text, ground) >= least, `${text} on ${ground}: ${contrast(text, ground)}`);
  // Only what is marked as a last value.
  for (const page of ['bar', 'popup']) {
    const rules = [...read(`../frontend/${page}.css`).matchAll(/([^{}]+)\{([^{}]*var\(--last-[^{}]*)\}/g)].map(([, selector]) => selector);
    assert.ok(rules.length >= 3);
    for (const rule of rules) assert.match(rule, /\.last\s*$/);
  }
});

test('the notices of the README are also in the app, and the symbols are the ones it names', () => {
  const plain = (text) => text.replace(/`|\]\([^)]*\)|\[|<[^>]+>/g, '').replace(/\s+/g, ' ');
  const readme = plain(read('../README.md'));
  const about = read('../frontend/popup.html').split('>정보</summary>')[1].split('</details>')[0];
  const notices = [...about.matchAll(/<p class="setting-help">(.*?)<\/p>/gs)].map(([, text]) => plain(text));
  assert.equal(notices.length, 3);
  for (const notice of notices) assert.ok(readme.includes(notice), notice);

  const folder = new URL('../frontend/service-logos/', import.meta.url);
  const sources = read('../THIRD_PARTY_NOTICES.md');
  // The folder may be taken out as a whole.
  for (const name of existsSync(folder) ? readdirSync(folder) : []) {
    const hash = createHash('sha256').update(readFileSync(new URL(name, folder))).digest('hex');
    assert.ok(sources.includes(`| \`${name}\` | \`${hash}\` |`), name);
  }
});
