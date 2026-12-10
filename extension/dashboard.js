// このウィンドウが全部を持つ。
//   1. GitHub の Actions ページを cookie 付きで取得 = スナップショット (別 API を叩かない)
//   2. そこから alive の socket URL と署名済み購読トークンを抜く
//   3. socket を張って購読。push は「変わった」の合図として扱う
//   4. 合図が来たらその run の partial (約 10KB) だけ取り直して状態を確定
//   5. repo ごとの列 + run カードで描画
// ページが持つ run は畳まれていないので、同一 repo で並列に走る run が全部並ぶ。

import { createBridge } from './bridge-client.js';
import { applySeedConfig, configPatch } from './seed-config.js';
import { createAliveWatchdog } from './alive-watchdog.js';
import { GH, parseRow, actionsPath, decodeChannel, runsFromEmbedded, missedRunning, ACTIVE, prFromBranchCommits } from './run-row.js';
import { runTime, sortReposByRecent } from './repo-order.js';
import { replaceRepoChannels, mergeRepoChannels, dropReposNotIn, allTokens, repoForTopic } from './channel-store.js';
import { loginVerdict, createLoginTracker } from './login-state.js';

const parser = new DOMParser();
const $ = id => document.getElementById(id);
const esc = s => String(s ?? '').replace(/[&<>"]/g, c => ({ '&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;' }[c]));

const state = {
  repos: [],
  socketUrl: null,
  tokenByTopicByRepo: new Map(),   // repo -> Map(topic -> 署名済み data-channel)。repo の読み込みで作り直す (#c135-26)
  runs: new Map(),           // "repo#checkSuiteId" -> run
  pending: new Map(),
  connected: false,          // alive watchdog から同期される (render / status 用)
  socketNote: '',
  lastMessageAt: null,       // alive から最後にフレームを受けた時刻 (ヘッダの「最終受信」)
  bridgeStatus: 'off', bridgeNote: '',
  lastLoadAt: null,
  // 初回スナップショットを取り終えた repo。ここに入るまで通知を出さない
  // (取り終える前は全 run が「初めて見た」= 新規扱いになり全件通知になる)
  bootstrapped: new Set()
};

const log = (...a) => { console.log('[live]', ...a); chrome.runtime.sendMessage({ target:'background', type:'log', args:a }).catch(()=>{}); };

/* ---------------- GitHub 読み取り ---------------- */
// parseRow (run 行 1 つの読み取り) は ./run-row.js へ切り出し済み (Refs ippoan/alc-app-s3#135)

// partial=true のときだけ XHR ヘッダを付ける。
// フルページに付けると GitHub が断片だけ返し、<head> にある
// link[rel="shared-web-socket"] が取れなくなる (行は断片に入るので
// run 一覧は出るのに socket だけ繋がらない、という出方をする)。
async function fetchDoc(path, { partial = false } = {}) {
  const headers = { 'Accept': 'text/html' };
  if (partial) headers['X-Requested-With'] = 'XMLHttpRequest';
  const r = await fetch(GH + path, { credentials: 'include', headers });
  if (!r.ok) {
    const e = new Error(`${path} -> ${r.status}`);
    // 未ログインだと private repo の Actions ページは 404。404 の本文も GitHub の HTML で
    // meta[name=user-login] を持つので、ログイン判定 (boot) の材料として載せる
    if (r.status === 404) e.doc = parser.parseFromString(await r.text(), 'text/html');
    throw e;
  }
  return parser.parseFromString(await r.text(), 'text/html');
}

// mode: 'replace' (Actions ページのフル読み込み。その repo の分を作り直す) |
//       'merge' (1 run だけの partial 読み込み。一覧全体を表さないので足すだけ)
function ingestChannels(doc, repo, mode = 'replace', extra = []) {
  const entries = [...extra];
  for (const el of doc.querySelectorAll('[data-channel]')) {
    const v = el.getAttribute('data-channel');
    const topic = decodeChannel(v);
    if (!topic) continue;
    if (!topic.startsWith('workflow_runs:') && !topic.startsWith('check_suites:')) continue;
    entries.push([topic, v]);
  }
  if (mode === 'merge') mergeRepoChannels(state.tokenByTopicByRepo, repo, entries);
  else replaceRepoChannels(state.tokenByTopicByRepo, repo, entries);
}

function apply(repo, r) {
  const key = `${repo}#${r.checkSuiteId}`;
  const prev = state.runs.get(key);
  // push の run の PR はコミットから引いた値 (resolvePrs) を持ち越す。読み直すたびに一度消えると、
  // その間に bridge へ送った snapshot / events で PR が抜ける
  const pr = r.pr || prCache.get(`${repo}@${r.sha}`) || (r.sha && prev?.sha === r.sha ? prev.pr : '') || '';
  state.runs.set(key, { repo, ...r, pr, seenAt: new Date().toISOString() });
  if (pr === '' && r.sha) prWanted = true;
  if (prev && prev.status === r.status) return null;
  return { repo, from: prev?.status, label: r.status, workflow: r.workflow, run: r.run,
           ref: r.ref, title: r.title, href: r.href, runId: r.runId, by: r.by, pr, t: new Date().toISOString() };
}

/* ---------------- run → PR 番号 ---------------- */
// pull_request の run は Actions ページに PR 番号がある。push の run (main・タグ) はコミットしか無いので、
// GitHub のコミット画面が使う /<repo>/branch_commits/<sha> (数百バイトの JSON) で PR を引く。API は叩かない。
// コミットと PR の対応は変わらないので、見つかったものは chrome.storage.local に覚えて 1 コミット 1 回だけ取る。
// 見つからなかったもの (直接 push 等) は 1 時間後に取り直す (後から PR に入ることがある)。ページに居る run の分だけ
const PR_CACHE_KEY = 'prBySha', PR_CACHE_MAX = 3000, PR_MISS_RETRY_MS = 3600 * 1000;
const prCache = new Map();          // "repo@sha" -> "892"
const prMissAt = new Map();         // "repo@sha" -> 見つからなかった時刻
let prLoaded = false, prBusy = false, prWanted = false;
async function resolvePrs() {
  if (prBusy) { prWanted = true; return; }
  prBusy = true;
  try {
    if (!prLoaded) {
      const saved = (await chrome.storage.local.get(PR_CACHE_KEY))[PR_CACHE_KEY] || {};
      for (const [k, v] of Object.entries(saved)) if (!prCache.has(k)) prCache.set(k, v);
      prLoaded = true;
    }
    do {
      prWanted = false;
      let changed = false, found = 0;
      for (const r of state.runs.values()) {
        if (r.pr || !r.sha) continue;
        const k = `${r.repo}@${r.sha}`;
        if (!prCache.has(k) && !(Date.now() - (prMissAt.get(k) || 0) < PR_MISS_RETRY_MS)) {
          try {
            const res = await fetch(`${GH}/${r.repo}/branch_commits/${r.sha}`,
              { credentials: 'include', headers: { 'Accept': 'application/json', 'X-Requested-With': 'XMLHttpRequest' } });
            if (!res.ok) throw new Error(`HTTP ${res.status}`);
            const pr = prFromBranchCommits(await res.json(), r.repo);
            if (pr) { prCache.set(k, pr); found++; } else prMissAt.set(k, Date.now());
          } catch (e) { prMissAt.set(k, Date.now()); log(`${r.repo}: コミット ${r.sha.slice(0, 7)} の PR を引けない`, String(e)); }
        }
        const pr = prCache.get(k);
        if (pr) { r.pr = pr; changed = true; }
      }
      if (found) {
        const keep = [...prCache].slice(-PR_CACHE_MAX);   // Map は入れた順。古いものから捨てる
        await chrome.storage.local.set({ [PR_CACHE_KEY]: Object.fromEntries(keep) });
      }
      if (changed) { render(); bridge.send({ type: 'snapshot', runs: snapshot() }); }
    } while (prWanted);
  } finally { prBusy = false; }
}

// Actions ページ = スナップショット。全 run が畳まれずに入っている。
// docs を渡すと読めた doc を積む (boot のログイン判定用)
async function loadRepo(repo, docs) {
  const doc = await fetchDoc(actionsPath(repo));
  docs?.push(doc);
  const link = doc.querySelector('link[rel="shared-web-socket"]');
  if (link) { state.socketUrl = link.getAttribute('href'); state.socketNote = ''; }
  else {
    state.socketNote = 'socket URL 無し (未ログイン?)';
    log(`${repo}: link[rel=shared-web-socket] が無い — 未ログインか、断片だけが返っている`);
  }

  // React 版 (今の GitHub) は run も channel も embeddedData の JSON にある。旧形式の行が来たらそちらも読む
  const script = doc.querySelector('script[data-target="react-app.embeddedData"]');
  let embedded = null;
  if (script) {
    try { embedded = runsFromEmbedded(JSON.parse(script.textContent)); }
    catch (e) { log(`${repo}: embeddedData を読めない`, String(e)); }
  }
  ingestChannels(doc, repo, 'replace', embedded?.channels || []);

  const first = !state.bootstrapped.has(repo);
  const changed = [];
  const runs = [...doc.querySelectorAll('.Box-row[id^="check_suite_"]')].map(parseRow).filter(Boolean);
  if (embedded) runs.push(...embedded.runs);
  // run が 0 で JSON も読めない = GitHub がまた形を変えた (#52)。黙って「読み込み中…」にしない
  if (!runs.length && !embedded) {
    log(`${repo}: Actions ページから run を読めない — run 行も embeddedData の workflowRuns も無い (#52)`);
  }
  for (const r of runs) {
    const ev = apply(repo, r);
    if (ev && !first) changed.push(ev);
  }
  // ページから押し出された「実行中」は 1 run ずつ取り直して結果を確かめる。取り直せなければ捨てる
  for (const key of missedRunning(state.runs, repo, runs)) {
    const { checkSuiteId, seenAt } = state.runs.get(key);
    try {
      const evs = await refreshRun(repo, checkSuiteId);
      if (!first) changed.push(...evs);
    } catch (e) { log(`${repo}: 取りこぼした run を取り直せない (${checkSuiteId})`, String(e)); }
    // seenAt が変わっていない = 行を読めなかった。結果が分からないので捨てる (本当に走っていれば次の push で戻る)
    if (state.runs.get(key)?.seenAt === seenAt) state.runs.delete(key);
  }
  state.bootstrapped.add(repo);
  state.lastLoadAt = new Date().toISOString();
  return changed;
}

// 1 run だけ軽く確定させる (約 10KB)
async function refreshRun(repo, checkSuiteId) {
  const doc = await fetchDoc(`/${repo}/actions/workflow-run/${checkSuiteId}`, { partial: true });
  const row = doc.querySelector('.Box-row[id^="check_suite_"]');
  if (!row) return [];
  ingestChannels(doc, repo, 'merge');   // 1 run 分の断片。repo の分を丸ごと置き換えない
  const r = parseRow(row);
  if (!r) return [];
  const ev = apply(repo, r);
  return ev ? [ev] : [];
}

/* ---------------- alive socket ---------------- */

function debounce(key, fn, ms = 700) {
  clearTimeout(state.pending.get(key));
  state.pending.set(key, setTimeout(fn, ms));
}

async function announce(events) {
  if (prWanted) resolvePrs();
  if (!events.length) return;
  render();
  bridge.send({ type: 'events', events });
  const { notify = false } = await chrome.storage.local.get('notify');   // 既定オフ
  const worth = events.filter(e =>
    /fail|cancel|timed|error|action required/i.test(e.label) ||
    // 新しく走り出したものだけ。初見で既に completed のものは過去分なので出さない。
    (!e.from && /running|queued|progress|waiting|pending/i.test(e.label)));
  if (notify && worth.length) chrome.runtime.sendMessage({ target:'background', type:'notify', events: worth }).catch(()=>{});
}

// alive の socket は **github.com のタブ** (content script) が持つ。
// 拡張ページから張ると Origin が chrome-extension:// になり 1006 で切られるため
// (v0.0.19 の DNR による Origin 書き換えでも直らなかった)。
// ここは socket URL と購読トークンを background に渡し、結果を受け取るだけ。
function connect() {
  if (!state.socketUrl) { alive.onConnectError('socket URL 無し'); return; }
  const tokens = [...allTokens(state.tokenByTopicByRepo).values()];
  return chrome.runtime.sendMessage({ target: 'background', type: 'alive-connect', url: state.socketUrl, tokens })
    .then(r => { if (!r?.ok) alive.onConnectError(r?.error || 'タブに接続できない'); })
    .catch(e => alive.onConnectError(e));
}
// relay の socket を閉じさせる (watchdog の張り直し / alive-reset の前段)
function closeRelay() {
  return chrome.runtime.sendMessage({ target: 'background', type: 'alive-close', reason: 'dashboard' }).catch(() => {});
}

// 再接続の判断は全部ここ (#25)。connect を頼んだら必ず N 秒の watchdog を張り、
// open/subscribed/ack が来なければ close → バックオフ付きで張り直す。
const alive = createAliveWatchdog({
  connect, close: closeRelay, boot: () => boot(),
  handshakeMs: 20000,            // relay 自身の握手タイムアウト (15s) より長く。先に relay が error を返す
  // 繋がった後の見張り (#28)。alive は定期フレームを送ってこないことがあるので、
  // 「無受信 = 死んでいる」と決めつけず **張り直して確かめる** 用の閾値。
  // 20 分ごとの boot より短く、通常の push 間隔より十分長く取る
  idleLimitMs: 10 * 60000,
  log,
  onChange: (st) => {
    state.connected = st.connected; state.socketNote = st.note; state.lastMessageAt = st.lastMessageAt;
    render();
  }
});

// content script からのイベントは background 経由で届く
chrome.runtime.onMessage.addListener((msg, sender, sendResponse) => {
  if (msg?.target !== 'dashboard') return;

  // 生存確認 (#30)。background の openDashboard が「URL は一致するが死んでいるタブ」を
  // 見分けるために打つ。答えなければ同じウィンドウで読み込み直される
  if (msg.type === 'ping') { sendResponse({ ok: true, version: chrome.runtime.getManifest().version }); return; }

  if (msg.type === 'alive-status') { alive.onStatus(msg); return; }
  // background からの強制再接続 (bridge / github.com 経由の alive-reset)
  if (msg.type === 'alive-reset') { alive.reset(msg.reason || 'alive-reset'); return; }

  if (msg.type === 'alive-message') {
    alive.onMessage(msg);            // 受信したことが socket が生きている唯一の証拠 (#28)
    state.lastMessageAt = alive.state.lastMessageAt;
    let m; try { m = JSON.parse(msg.data); } catch { return; }
    chrome.storage.local.get('rawSamples').then(({ rawSamples = [] }) =>
      chrome.storage.local.set({ rawSamples: [String(msg.data).slice(0, 1000), ...rawSamples].slice(0, 50) }));

    const topic = m.ch ? (decodeChannel(m.ch) || m.ch) : null;
    const repo = topic ? repoForTopic(state.tokenByTopicByRepo, topic) : null;
    if (topic?.startsWith('check_suites:') && repo) {
      const id = topic.split(':')[1];
      debounce(topic, () => refreshRun(repo, id).then(announce).catch(err => log('refreshRun', String(err))));
    } else {
      for (const rp of repo ? [repo] : state.repos) {
        debounce('repo:' + rp, () => loadRepo(rp).then(evs => { announce(evs); alive.ensure(); })
          .catch(err => log('loadRepo', String(err))), 1200);
      }
    }
  }
});

/* ---------------- 描画 ---------------- */

const cls = s =>
  /success/i.test(s)                                          ? 's-ok'  :
  ACTIVE.test(s)                                              ? 's-run' :
  /fail|cancel|timed|error|action required/i.test(s)          ? 's-bad' : 's-idle';
// 並び: 実行中だけ上に寄せ、あとは新しい順。
// 以前は失敗も上に固定していたが、36 分前の failed が直近の success より上に来て
// 「ソートされていない」ように見えた。失敗は赤い帯で十分目立つので時系列に戻す。
const RANK = s => (s === 's-run' ? 0 : 1);

function ago(t) {
  if (!t) return '';
  const d = (Date.now() - new Date(t)) / 1000;
  if (d < 60) return `${Math.max(0, d|0)}秒前`;
  if (d < 3600) return `${d/60|0}分前`;
  if (d < 86400) return `${d/3600|0}時間前`;
  return `${d/86400|0}日前`;
}

// 実行時間。終わった run は GitHub の表示 (`1m 5s`) をそのまま、実行中は開始 (`at`) からの経過を
// 5 秒ごとの render で数え上げる (行の表示は取得した瞬間の値で止まっているため)
function elapsed(t) {
  const d = Math.max(0, (Date.now() - new Date(t)) / 1000 | 0);
  const h = d / 3600 | 0, m = d % 3600 / 60 | 0, s = d % 60;
  return h ? `${h}h ${m}m` : m ? `${m}m ${s}s` : `${s}s`;
}
// repo ごとに出すカードの上限。多いと 1 列が縦に長すぎて他の repo が画面外に押し出される
const MAX_CARDS_PER_REPO = 7;
const duration = r =>
  cls(r.status) === 's-run' ? (r.at ? elapsed(r.at) : '') : (r.duration || '');

function card(r) {
  const dur = duration(r);
  return `<a class="card ${cls(r.status)}" href="${esc(r.href)}" target="_blank" rel="noopener">
    <span class="dot"></span>
    <div class="ttl" title="${esc(r.title)}">${esc(r.title) || '<span style="opacity:.6">(no title)</span>'}</div>
    <div class="when">${esc(r.status)}<br>${dur ? `⏱ ${esc(dur)} · ` : ''}${ago(r.at)}</div>
    <div class="meta">${esc(r.workflow)} <b>#${esc(r.run)}</b>${
      r.ref ? `<span class="tag">${esc(r.ref)}</span>` : ''}${r.by ? ` · ${esc(r.by)}` : ''}</div>
  </a>`;
}

function render() {
  $('live').className = 'live ' + (state.connected ? 'on' : 'off');
  // 「接続中」だけでは half-open を見抜けない (#28)。最後にフレームを受けた時刻を必ず併記する
  const recv = state.lastMessageAt != null
    ? `最終受信 ${new Date(state.lastMessageAt).toLocaleTimeString()} (${ago(state.lastMessageAt)})`
    : '最終受信 —';
  $('meta').textContent = `${state.repos.length} repos · ${state.runs.size} runs · ${
    state.connected ? 'socket 接続中' : ('未接続' + (state.socketNote ? ` (${state.socketNote})` : ''))} · ${
    recv} · ${state.lastLoadAt ? new Date(state.lastLoadAt).toLocaleTimeString() : '—'}`;

  const byRepo = new Map(state.repos.map(r => [r, []]));
  for (const r of state.runs.values()) {
    if (!byRepo.has(r.repo)) byRepo.set(r.repo, []);
    byRepo.get(r.repo).push(r);
  }

  // repo の並び: 直近に run が動いた repo を上に。設定の順のままだと、動いている repo が
  // 下の方に埋もれてスクロールしないと見えない。run の無い repo (読み込み中) は末尾
  const html = sortReposByRecent([...byRepo.entries()]).map(([repo, runs]) => {
    runs.sort((a, b) => (RANK(cls(a.status)) - RANK(cls(b.status))) ||
                        runTime(b).localeCompare(runTime(a)));
    const active = runs.filter(r => cls(r.status) === 's-run').length;
    const bad    = runs.filter(r => cls(r.status) === 's-bad').length;
    return `<section>
      <h2>${esc(repo)}<span class="count">${
        bad ? `<span style="color:var(--bad)">✕ ${bad}</span> · ` : ''}${
        active ? `<span style="color:var(--run)">● ${active} 実行中</span> · ` : ''}${runs.length} runs</span></h2>
      <div class="cards">${runs.slice(0, MAX_CARDS_PER_REPO).map(card).join('') ||
        '<div class="card s-idle"><span class="dot"></span><div class="ttl" style="opacity:.6">読み込み中…</div></div>'}</div>
    </section>`;
  }).join('');

  const rc = state.remoteConfig;
  $('grid').innerHTML = html || `<div class="empty">設定で repo を追加してください。${
    rc && !rc.ok ? `<br>共通設定 (${esc(rc.repo)}) を取れていません: ${esc(rc.error)} — github.com にログインしているか確認` : ''}</div>`;
}

/* ---------------- Linux 側リレー ---------------- */

const snapshot = () => [...state.runs.values()].map(r => ({
  repo: r.repo, workflow: r.workflow, run: r.run, status: r.status, ref: r.ref,
  title: r.title, href: r.href, runId: r.runId, by: r.by, at: r.at, duration: r.duration, pr: r.pr || ''
}));

const login = createLoginTracker();   // boot ごとのログイン判定。変わったときだけ bridge へ送る

const bridge = createBridge({
  role: 'extension',
  getUrl: async () => (await chrome.storage.local.get('bridgeUrl')).bridgeUrl || '',
  log,
  onStatus: (st, note) => {
    state.bridgeStatus = st; state.bridgeNote = note || '';
    const el = $('bridge');
    if (el) {
      el.textContent = 'bridge: ' + ({ open: '接続中', connecting: '接続中…', closed: '切断', error: 'エラー', off: '未設定' }[st] || st);
      el.style.color = st === 'open' ? 'var(--ok)' : (st === 'off' ? 'var(--dim)' : 'var(--bad)');
    }
    if (st === 'open') {
      bridge.send({ type: 'hello', role: 'extension', repos: state.repos, version: chrome.runtime.getManifest().version });
      bridge.send({ type: 'snapshot', runs: snapshot() });
      // bridge の再起動で状態が消えるので、分かっているログイン状態を送り直す
      const l = login.last();
      if (l) bridge.send({ type: 'login', ...l });
    }
  },
  onCommand: (msg) => {
    switch (msg.command) {
      case 'refresh':  boot(); break;
      case 'set-config': {
        const patch = configPatch(msg);
        chrome.storage.local.set(patch).then(() => { bridge.send({ type: 'ack', command: 'set-config', applied: patch }); boot(); });
        break;
      }
      case 'snapshot': bridge.send({ type: 'snapshot', runs: snapshot() }); break;
      case 'status': sendStatus(); break;
      case 'alive-reset':
        // background が受け口 (同じコマンドを受けて、こちらへ {type:'alive-reset'} を転送してくる)。
        // ここでも reset すると二重に close → connect になるので何もしない
        break;
      case 'reload':
        // 同上。reload は background に一本化してある (#30)。ここで runtime.reload()
        // すると空ウィンドウが残る
        break;
      case 'open-dashboard':
        // 自分が開いている = もう開いている。前面に出すだけ background に頼む
        chrome.runtime.sendMessage({ target: 'background', type: 'open-dashboard', mode: msg.mode }).catch(() => {});
        break;
      default: log('unknown command', msg.command);
    }
  }
});
chrome.storage.onChanged.addListener(c => { if (c.bridgeUrl) bridge.connect(); });

// 診断用。alive socket の状態を Linux 側から見る。
// ダッシュボード側 (watchdog) だけでなく background の aliveState と relay の ping
// (readyState / tokens) も載せ、「CONNECTING で固まっている」のか「socket が無い」のかを区別できるようにする (#25)
async function sendStatus() {
  const bg = await chrome.runtime.sendMessage({ target: 'background', type: 'alive-state' }).catch(e => ({ ok: false, error: String(e) }));
  const w = alive.snapshot();
  bridge.send({ type: 'status',
    version: chrome.runtime.getManifest().version,
    alive: { connected: w.connected, hasSocketUrl: !!state.socketUrl,
             subscribedTopics: allTokens(state.tokenByTopicByRepo).size, note: w.note,
             fails: w.fails, backoffMs: w.backoff,
             lastState: w.lastState, lastStateAt: w.lastStateAt ? new Date(w.lastStateAt).toISOString() : null,
             lastConnectAt: w.lastConnectAt ? new Date(w.lastConnectAt).toISOString() : null,
             // 「繋がっている」の実体。idleMs が idleLimitMs に近いまま伸びるなら half-open (#28)
             lastMessageAt: w.lastMessageAt != null ? new Date(w.lastMessageAt).toISOString() : null,
             idleMs: w.idleMs, idleLimitMs: w.idleLimitMs, idleResets: w.idleResets,
             watchdogArmed: w.watchdogArmed, idleArmed: w.idleArmed, reconnectPending: w.reconnectPending,
             nextRetryAt: w.nextRetryAt ? new Date(w.nextRetryAt).toISOString() : null,
             background: bg },
    repos: state.repos, runs: state.runs.size, lastLoadAt: state.lastLoadAt,
    bridge: state.bridgeStatus });
}

/* ---------------- 起動 ---------------- */

async function boot() {
  await applySeedConfig(log);   // extension/ の config.json と repo の config.json を取り込む (変わったときだけ)
  const { repos = [], remoteConfigStatus } = await chrome.storage.local.get(['repos', 'remoteConfigStatus']);
  state.repos = repos;
  state.remoteConfig = remoteConfigStatus;   // repo 未設定の画面で「共通設定が取れなかった理由」を出す
  dropReposNotIn(state.tokenByTopicByRepo, repos);   // set-config で repo を減らしたとき、外れた分を捨てる
  // repo が空でもリレーには繋ぐ (Linux 側から set-config できるように)。
  // 以前はここで return していて、repo 未設定だと bridge が「—」のまま動かなかった。
  bridge.ensure();
  if (!repos.length) { render(); return; }

  // ログイン判定の材料: 読めた doc と 404 の本文だけ (ネットワーク失敗や 404 以外の非 2xx は入れない)
  const docs = [];
  for (const repo of repos) {
    try { announce(await loadRepo(repo, docs)); }
    catch (e) { if (e.doc) docs.push(e.doc); log('loadRepo failed', repo, String(e)); }
  }
  const verdict = loginVerdict(docs);
  const changed = verdict && login.observe(verdict.user);
  if (changed) {
    log(changed.loggedIn ? `GitHub にログイン済み (${changed.user})` : 'GitHub のログインが切れている');
    bridge.send({ type: 'login', ...changed });
  }
  render();
  bridge.send({ type: 'snapshot', runs: snapshot() });   // 読み込み後の状態で bridge を上書きする。reload 直後は hello 時の snapshot が 0 件で、その間に終わった run が bridge に「実行中」のまま残った
  resolvePrs();      // push の run の PR をコミットから引く (引けたら snapshot を送り直す)
  alive.onBoot();    // 未接続なら無条件で close → connect (CONNECTING で固まった relay もここで叩き直す)
  bridge.ensure();
}

$('opts').addEventListener('click', () => chrome.runtime.openOptionsPage());
// 再読込 = 拡張ごと再起動する (ページ内の再取得ではなく)。background も含めて
// 立ち上げ直し、作業ツリーの extension/ の変更もそれで拾う。
// **ここで chrome.runtime.reload() を呼んではいけない** (#30): ページは死ぬのに
// ウィンドウは残り、開き直しで空ウィンドウが 1 枚増える。background に頼むと
// reloadSelf がこのタブを about:blank に差し替えてから reload し、後で **同じタブに**
// 読み込み直す (閉じて開き直すと前面に出ない → #32)。
$('reload').addEventListener('click', async () => {
  $('reload').disabled = true; $('reload').textContent = '再起動中…';
  // このタブは background に about:blank へ差し替えられるので、応答は返ってこなくてよい
  chrome.runtime.sendMessage({ target: 'background', type: 'command', command: 'reload', reopen: true })
    .catch(() => {});
});
chrome.storage.onChanged.addListener((c) => { if (c.repos) boot(); });

$('ver').textContent = `v${chrome.runtime.getManifest().version}`;
boot();
setInterval(render, 5000);                 // 相対時刻の更新
setInterval(() => { boot(); }, 20 * 60000); // 署名トークンは時限なので定期的に取り直す
