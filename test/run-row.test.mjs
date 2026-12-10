// run 行の読み取り (extension/run-row.js) の単体テスト。DOM は使わず偽の row で回す。
import test from 'node:test';
import assert from 'node:assert/strict';
import { parseRow, GH, actionsPath, statusText, parseEmbeddedRun, runsFromEmbedded, triggerOf, prFromBranchCommits } from '../extension/run-row.js';

const el = (textContent, attrs = {}) => ({ textContent, getAttribute: name => attrs[name] ?? null });

// querySelector(selector) を selector 文字列ごとの返り値で答える偽の row。
// 表に無い selector には null を返す (= その要素が行に無い)
function fakeRow({ id = 'check_suite_111', text = '', select = {} } = {}) {
  return { id, textContent: text, querySelector: sel => select[sel] ?? null };
}

const RUN_LINK = el('', {
  'aria-label': 'completed successfully: Run 328 of Build and Deploy Firmware. fix(log): something (#229)',
  href: '/ippoan/alc-app-s3/actions/runs/999'
});
const REF_LINK = 'a[href*="/tree/"], a[href*="/releases/tag/"]';

test('branch のリンクと Bot の .Label が両方ある行 → ref は branch 名', () => {
  // 実 DOM では Bot バッジが branch リンクより前に出る。修正前の
  // querySelector('a[href*="/tree/"], a[href*="/releases/tag/"], .Label') は DOM 順で最初の一致 =
  // .Label を返すので、ここは `Bot` になっていた (ippoan/alc-app-s3#135 の #328)
  const bot = el('Bot');
  const row = fakeRow({
    text: 'Build and Deploy Firmware #328: Commit abc pushed by github-actions [Bot] main',
    select: {
      'a[aria-label]': RUN_LINK,
      'a[href*="/tree/"], a[href*="/releases/tag/"], .Label': bot,
      [REF_LINK]: el('  main  ', { href: '/ippoan/alc-app-s3/tree/main' }),
      '.Label': bot,
      'relative-time': el('', { datetime: '2026-09-11T06:00:00Z' })
    }
  });
  const r = parseRow(row);
  assert.equal(r.ref, 'main');
  assert.equal(r.checkSuiteId, '111');
  assert.equal(r.runId, '999');
  assert.equal(r.href, GH + '/ippoan/alc-app-s3/actions/runs/999');
  assert.equal(r.status, 'completed successfully');
  assert.equal(r.run, '328');
  assert.equal(r.workflow, 'Build and Deploy Firmware');
  assert.equal(r.title, 'fix(log): something (#229)');
  assert.equal(r.at, '2026-09-11T06:00:00Z');
});

test('タグのリンクだけの行 → ref はタグ名', () => {
  const row = fakeRow({
    select: {
      'a[aria-label]': RUN_LINK,
      [REF_LINK]: el('v0.0.162', { href: '/ippoan/gh-actions-live/releases/tag/v0.0.162' })
    }
  });
  assert.equal(parseRow(row).ref, 'v0.0.162');
});

test('リンクが無く .Label だけの行 → ref は .Label の文字列 (従来どおり)', () => {
  const row = fakeRow({
    select: { 'a[aria-label]': RUN_LINK, '.Label': el(' fix/226-3-ring-skip-psram-probe-word ') }
  });
  assert.equal(parseRow(row).ref, 'fix/226-3-ring-skip-psram-probe-word');
});

test('ref は 40 文字で切り詰める', () => {
  const long = 'fix/' + 'x'.repeat(60);
  const row = fakeRow({
    select: { 'a[aria-label]': RUN_LINK, [REF_LINK]: el(long, { href: '/o/r/tree/' + long }) }
  });
  assert.equal(parseRow(row).ref, long.slice(0, 40));
  assert.equal(parseRow(row).ref.length, 40);
});

test('ref になる要素が何も無い行 → 空文字', () => {
  const row = fakeRow({ select: { 'a[aria-label]': RUN_LINK } });
  assert.equal(parseRow(row).ref, '');
});

test('run のリンクが無い / aria-label の形が違う行 → null', () => {
  assert.equal(parseRow(fakeRow()), null);
  assert.equal(parseRow(fakeRow({ select: { 'a[aria-label]': el('', { 'aria-label': 'something else' }) } })), null);
});

test('ストップウォッチ隣の span → duration (空白は詰める)、無い行は空文字', () => {
  const row = fakeRow({
    select: { 'a[aria-label]': RUN_LINK, '.octicon-stopwatch + span': el('\n        1m   5s\n      ') }
  });
  assert.equal(parseRow(row).duration, '1m 5s');
  assert.equal(parseRow(fakeRow({ select: { 'a[aria-label]': RUN_LINK } })).duration, '');
});

test('Actions ページは素の /actions — ?react=false は GitHub に無視される (#52、2026-10-21)', () => {
  assert.equal(actionsPath('ippoan/gh-actions-live'), '/ippoan/gh-actions-live/actions');
});

// 署名済み data-channel の形 (`<base64 JSON>--<署名>`)
const ch = c => Buffer.from(JSON.stringify({ c, t: 1792554104 })).toString('base64') + '--sig';

// React 版 Actions ページの embeddedData にある run 1 件 (2026-10-21 の実物から必要な欄だけ)
const RUN = {
  name: 'CI', runNumber: 93, id: '39361283062', workflowName: 'CI',
  runUrl: 'https://github.com/ippoan/gh-actions-live/actions/runs/39361283062',
  title: 'feat(extension): ダッシュボードのカードに run の実行時間を出す (#55)',
  state: { status: 'WORKFLOW_RUN_STATUS_COMPLETED', conclusion: 'WORKFLOW_RUN_CONCLUSION_SUCCESS' },
  createdAt: { timestamp: '2026-10-20T02:52:42Z', isCurrentYear: true },
  branch: { name: 'refs/heads/main', url: '/ippoan/gh-actions-live/tree/refs/heads/main', title: 'main' },
  timing: { kind: 'WORKFLOW_RUN_TIMING_KIND_DURATION', text: '27s' },
  aliveChannel: ch('check_suites:106662649040'),
  description: { action: 'pushed', actorName: 'ippoan-ci-bot[bot]', actorType: 'WORKFLOW_RUN_ACTOR_TYPE_BOT' }
};

test('embeddedData の run → parseRow と同じ形', () => {
  assert.deepEqual(parseEmbeddedRun(RUN), {
    checkSuiteId: '106662649040', runId: '39361283062',
    href: 'https://github.com/ippoan/gh-actions-live/actions/runs/39361283062',
    status: 'completed successfully', run: '93', workflow: 'CI',
    title: 'feat(extension): ダッシュボードのカードに run の実行時間を出す (#55)',
    ref: 'main', by: 'ippoan-ci-bot', at: '2026-10-20T02:52:42Z', duration: '27s', pr: '', sha: ''
  });
});

test('実行中・branch 無しの run → duration と ref は空', () => {
  const r = parseEmbeddedRun({ ...RUN, branch: undefined,
    state: { status: 'WORKFLOW_RUN_STATUS_IN_PROGRESS' },
    timing: { kind: 'WORKFLOW_RUN_TIMING_KIND_IN_PROGRESS', text: 'In progress' } });
  assert.equal(r.status, 'currently running');
  assert.equal(r.duration, '');
  assert.equal(r.ref, '');
});

test('state → 旧 UI の aria-label と同じ文言 (bridge の正規表現が見る語彙)', () => {
  const s = (status, conclusion) => statusText({ status: 'WORKFLOW_RUN_STATUS_' + status,
    conclusion: conclusion && 'WORKFLOW_RUN_CONCLUSION_' + conclusion });
  assert.equal(s('COMPLETED', 'SUCCESS'), 'completed successfully');
  assert.equal(s('COMPLETED', 'FAILURE'), 'failed');
  assert.equal(s('COMPLETED', 'SKIPPED'), 'skipped');
  assert.equal(s('COMPLETED', 'CANCELLED'), 'cancelled');
  assert.equal(s('COMPLETED', 'TIMED_OUT'), 'timed out');
  assert.equal(s('COMPLETED', 'ACTION_REQUIRED'), 'action required');
  assert.equal(s('IN_PROGRESS'), 'currently running');
  assert.equal(s('QUEUED'), 'queued');
  assert.equal(s('WAITING'), 'waiting');
});

test('embeddedData 全体 → run と購読 channel (repo の workflow_runs と run の check_suites)', () => {
  const route = ch('workflow_runs:1342560199');
  const got = runsFromEmbedded({ payload: { allWorkflowRunsRoute: { aliveChannel: route, workflowRuns: [RUN, { ...RUN, aliveChannel: 'broken' }] } } });
  assert.equal(got.runs.length, 1);
  assert.deepEqual(got.channels, [['workflow_runs:1342560199', route], ['check_suites:106662649040', RUN.aliveChannel]]);
  assert.equal(runsFromEmbedded({ payload: {} }), null);
});

test('missedRunning: ページの一番古い run より前に始まり、ページに居ない実行中だけ返す', async () => {
  const { missedRunning } = await import('../extension/run-row.js');
  const run = (id, status, at, repo = 'o/a') => [`${repo}#${id}`, { repo, checkSuiteId: id, status, at }];
  const stored = new Map([
    run('1', 'currently running', '2026-11-21T02:31:21Z'),     // 押し出された実行中 → 返す
    run('2', 'failed', '2026-11-20T00:00:00Z'),                // 終わった run → 触らない
    run('3', 'queued', '2026-12-04T01:00:00Z'),                // ページの一番古いより新しい → 触らない
    run('4', 'queued', null),                                  // 時刻の無い run (push で現れたばかり) → 触らない
    run('5', 'currently running', '2026-11-01T00:00:00Z', 'o/b'), // 別 repo → 触らない
    run('9', 'currently running', '2026-12-04T00:00:00Z'),     // ページに居る → 触らない
  ]);
  const page = [{ checkSuiteId: '9', at: '2026-12-04T00:00:00Z' }, { checkSuiteId: '8', at: '2026-12-04T02:00:00Z' }];
  assert.deepEqual(missedRunning(stored, 'o/a', page), ['o/a#1']);
  // ページに時刻が 1 つも無い (読めなかった / 空) ときは何もしない
  assert.deepEqual(missedRunning(stored, 'o/a', [{ checkSuiteId: '9', at: null }]), []);
  assert.deepEqual(missedRunning(stored, 'o/a', []), []);
});

// ippoan/alc-app の 2026-12-10 の実物 (description だけ)
test('pull_request の run → PR 番号、push の run → コミット', () => {
  const pr = parseEmbeddedRun({ ...RUN, description: { primaryText: 'Pull request', linkText: '#892', linkUrl: '/ippoan/alc-app/pull/892', action: 'opened' } });
  assert.equal(pr.pr, '892'); assert.equal(pr.sha, '');
  const push = parseEmbeddedRun({ ...RUN, description: { primaryText: 'Commit', linkText: 'a795b53', linkUrl: '/ippoan/alc-app/commit/a795b538435c276e939e4c0d39bf2d4c1bc8024a', action: 'pushed' } });
  assert.equal(push.pr, '55'); assert.equal(push.sha, 'a795b538435c276e939e4c0d39bf2d4c1bc8024a');   // RUN の title が (#55) で終わる
  const cut = parseEmbeddedRun({ ...RUN, title: 'feat(cam-ext): 拡張の入れ方に 32 ビットの Windows (Windows 7 の PC 等) 向けの alc-cam…',
    description: { primaryText: 'Commit', linkUrl: '/ippoan/alc-app/commit/90aeec57b19c9198c8b955475f3ec89e90cf5baa' } });
  assert.deepEqual([cut.pr, cut.sha], ['', '90aeec57b19c9198c8b955475f3ec89e90cf5baa']);   // 切られた title → branch_commits で引く
  const manual = parseEmbeddedRun({ ...RUN, description: { primaryText: 'Manually run', actorName: 'x' } });
  assert.deepEqual([manual.pr, manual.sha], ['', '']);
  assert.deepEqual(triggerOf('/o/r/pull/12/'), { pr: '12', sha: '' });
  // squash merge の title 末尾 (#N) が残っていれば fetch せずに取る。切られた title (…) では取れない
  assert.deepEqual(triggerOf('/o/r/commit/abcdef1', 'fix: x (#229)'), { pr: '229', sha: 'abcdef1' });
  assert.deepEqual(triggerOf('/o/r/commit/abcdef1', 'feat: 長い説明 (#2…'), { pr: '', sha: 'abcdef1' });
  assert.deepEqual(triggerOf(undefined, 'Tag Release (#3)'), { pr: '', sha: '' });   // コミットの無い run の title は信じない
  assert.deepEqual(triggerOf(null), { pr: '', sha: '' });
});

test('1 run の partial (旧形式の行) からも PR / コミットを読む', () => {
  const pull = fakeRow({ select: { 'a[aria-label]': RUN_LINK, 'a[href*="/pull/"]': el('#892', { href: '/ippoan/alc-app/pull/892' }) } });
  assert.equal(parseRow(pull).pr, '892');
  const commit = fakeRow({ select: { 'a[aria-label]': RUN_LINK, 'a[href*="/commit/"]': el('a795b53', { href: '/ippoan/alc-app/commit/a795b538435c276e939e4c0d39bf2d4c1bc8024a' }) } });
  assert.deepEqual([parseRow(commit).pr, parseRow(commit).sha], ['229', 'a795b538435c276e939e4c0d39bf2d4c1bc8024a']);   // RUN_LINK の title が (#229) で終わる
});

test('branch_commits の JSON → コミットを入れた PR (タグの run も同じコミットで引ける)', () => {
  const d = { branches: [{ branch: 'main', prs: [{ number: 892, showPrefix: false, repo: { name: 'alc-app', ownerLogin: 'ippoan' } }] }], tags: ['v0.0.683'] };
  assert.equal(prFromBranchCommits(d, 'ippoan/alc-app'), '892');
  assert.equal(prFromBranchCommits(d, 'IPPOAN/ALC-APP'), '892');
  assert.equal(prFromBranchCommits(d, 'other/repo'), '');           // 他 repo の PR は採らない
  assert.equal(prFromBranchCommits({ branches: [{ branch: 'main', prs: [] }], tags: [] }, 'ippoan/alc-app'), '');   // 直接 push
  assert.equal(prFromBranchCommits(null, 'o/r'), '');
});
