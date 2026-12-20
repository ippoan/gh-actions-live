//! `POST /mcp` — bridge が持っている全 repo の run を、MCP のツール 1 本と MCP Apps のビュー
//! (Claude の会話の中に出るウィジェット) で見せる (Refs #62)。
//!
//! - Streamable HTTP の stateless な JSON 応答だけを実装する (SSE も session も持たない)。
//!   リクエスト 1 本 = JSON-RPC 1 通 (配列のバッチも受ける)
//! - データは拡張 (ログイン済みのブラウザ) が流した snapshot / events の写しだけ。
//!   **GitHub の API は叩かない** (レート制限に当てない。ユーザーの決定)
//! - モデルに見せるツール (`actions_dashboard`) は要約のテキストだけを返す。Claude Code は
//!   `structuredContent` があると text の代わりにそれをモデルへ渡し、42 repo 分 (9 万字) が毎回
//!   上限超えでファイルに退避された (#62 の実機確認)。repo ごとの run はビュー専用のツール
//!   (`actions_dashboard_data`、`_meta.ui.visibility = ["app"]`) の `structuredContent` で渡す
//! - ビューは sandbox の iframe で動き、5 秒ごとにホスト経由で更新する。ホストが serverTools を出せば
//!   `tools/call` でビュー専用のツールを、serverResources だけなら `resources/read` でデータ用リソース
//!   (`DATA_URI` / `DATA_URI_UI`) を読む (Claude desktop の Code タブは後者だけ)。
//!   iframe は Claude のデスクトップアプリ (Windows) 側に出るので、Linux の bridge へ直接 ws は張らない
//! - 書き込みの口は無い (読み取り専用)。8799 に届く者には今でも `GET /` で同じ程度の情報が見えている

use std::cmp::Reverse;
use std::collections::HashMap;

use serde_json::{Value, json};

use crate::watch::{field, is_active, is_bad, run_key};

pub const TOOL: &str = "actions_dashboard";
/// ビュー専用 (モデルには出さない)。repo ごとの run を structuredContent で返す
pub const DATA_TOOL: &str = "actions_dashboard_data";
/// actions_dashboard の結果の `_meta` に載せるウィジェット用データのキー (dashboard.html と同じ)
pub const META_KEY: &str = "gh-actions-live/dashboard";
/// ウィジェットの URI。HTML のハッシュを入れる: Claude のアプリはウィジェットを URI ごとにセッションを
/// またいで使い回すので、URI が同じだと直した HTML が描かれない (#62。読み出しは来るのに古い版が出た)
pub fn view_uri() -> String {
    format!("ui://gh-actions-live/dashboard-{:07x}.html", view_hash())
}
/// MCP Apps の HTML リソースの mimeType (ext-apps の RESOURCE_MIME_TYPE と同値)
pub const MIME: &str = "text/html;profile=mcp-app";
/// ウィジェットが `resources/read` で読むデータ (後ろに `?repo=…&since=…` を付けてよい)。
/// ホストの代理が scheme で絞るかは未確認なので、`ui://` の形も同じ処理で受ける
pub const DATA_URI: &str = "gh-actions-live://dashboard";
pub const DATA_URI_UI: &str = "ui://gh-actions-live/data";
const VIEW_HTML: &str = include_str!("../widget/dashboard.html");
/// repo ごとに返す run の上限 (拡張のダッシュボードの MAX_CARDS_PER_REPO と同じ)
pub const MAX_RUNS_PER_REPO: usize = 7;
/// 知らない版を言われたときに返す版
const LATEST_PROTOCOL: &str = "2025-06-18";
const PROTOCOLS: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];

/// ビューは外から何も読まない (ext-apps も CDN から読まず、ホストとの通信を HTML の中に持つ)
/// ウィジェットの版: bridge の版 + HTML の中身のハッシュ (先頭 7 桁)。見出しに出して、ホストが古い HTML を
/// 使い回していないかを画面で見分ける (Claude のアプリはセッション中に読み直さない、#62)
pub fn view_version() -> String {
    format!("v{}+{:07x}", env!("CARGO_PKG_VERSION"), view_hash())
}

/// HTML の中身のハッシュ (先頭 28 bit)。FNV-1a: HTML が変われば変わればよいので暗号的な強さは要らない
fn view_hash() -> u64 {
    VIEW_HTML.bytes().fold(0xcbf29ce484222325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3)) >> 36
}

pub fn view_html() -> String {
    VIEW_HTML.replace("__WIDGET_VERSION__", &view_version())
}

/// 拡張のダッシュボードの `cls()` と同じ分類: ok / run / bad / idle
pub fn state_class(status: &str) -> &'static str {
    let s = status.to_lowercase();
    if s.contains("success") {
        "ok"
    } else if is_active(&s) {
        "run"
    } else if is_bad(&s) || s.contains("action required") {
        "bad"
    } else {
        "idle"
    }
}

fn run_time(r: &Value) -> String {
    let at = field(r, "at");
    if at.is_empty() { field(r, "seenAt") } else { at }
}

/// 終わりの知らせ (events) を取りこぼした「実行中」の run を、snapshot に照らして捨てる。捨てた key を返す。
///
/// snapshot は Actions ページに今出ている run だけで、bridge はそれを置き換えずに重ねる (lib.rs)。
/// 取りこぼした run は Actions ページから押し出されると誰も上書きせず、何週間も「実行中」のまま残った
/// (nuxt-dtako-admin CI #2993: 11/21 に失敗で終わったのに 12/4 まで currently running)。
/// その repo の snapshot の一番古い run より前に始まって snapshot に居ない実行中の run は、ページから
/// 押し出された = 結果が分からないので捨てる。本当にまだ走っていれば、終わったときの events で戻る
pub fn prune_missed(runs: &mut HashMap<String, Value>, snapshot: &[Value]) -> Vec<String> {
    let mut oldest: HashMap<String, String> = HashMap::new();
    for r in snapshot {
        let t = run_time(r);
        if t.is_empty() {
            continue;
        }
        let o = oldest.entry(field(r, "repo")).or_insert_with(|| t.clone());
        if t < *o {
            *o = t;
        }
    }
    let shown: std::collections::HashSet<String> = snapshot.iter().map(run_key).collect();
    let stale: Vec<String> = runs
        .iter()
        .filter(|(k, r)| {
            let t = run_time(r);
            !shown.contains(*k)
                && is_active(&field(r, "status"))
                && !t.is_empty()
                && oldest.get(&field(r, "repo")).is_some_and(|o| t < *o)
        })
        .map(|(k, _)| k.clone())
        .collect();
    for k in &stale {
        runs.remove(k);
    }
    stale
}

/// 拡張の push (events) で初めて現れた run に、その event の観測時刻 `t` を `seenAt` として持たせる。
/// 開始時刻ではなく拡張が最初に見た時刻。経過時間は実際より短く出うる (拡張の seenAt と同じ)
pub fn fill_seen_at(run: &mut serde_json::Map<String, Value>, ev: &serde_json::Map<String, Value>) {
    let has = |k: &str| run.get(k).and_then(Value::as_str).is_some_and(|s| !s.is_empty());
    if has("at") || has("seenAt") {
        return;
    }
    if let Some(t) = ev.get("t").and_then(Value::as_str).filter(|t| !t.is_empty()) {
        run.insert("seenAt".into(), t.into());
    }
}

/// ツールの引数のうち絞り込み。`repo`: repo 名 (完全一致か `owner/` を省いた名前の一致を優先し、無ければ部分一致)。
/// `since`: この時刻 (ISO 8601、UTC の `Z` 付き) 以降に始まった run だけ。PR を出した repo をその時刻から見る用
#[derive(Default)]
pub struct Query<'a> {
    pub repo: Option<&'a str>,
    pub since: Option<&'a str>,
}

impl<'a> Query<'a> {
    pub fn from_args(args: &'a Value) -> Self {
        let get = |k: &str| args[k].as_str().map(str::trim).filter(|s| !s.is_empty());
        Self { repo: get("repo"), since: get("since") }
    }
}

/// 一覧に出す run 1 本の形
fn run_view(r: &Value) -> Value {
    json!({
        "workflow": field(r, "workflow"), "run": field(r, "run"), "status": field(r, "status"),
        "state": state_class(&field(r, "status")), "title": field(r, "title"), "ref": field(r, "ref"),
        "by": field(r, "by"), "href": field(r, "href"), "at": run_time(r), "duration": field(r, "duration"),
        // run の元の PR の番号 (拡張が付ける。push の run はコミットから引いた値。分からなければ "")
        "pr": field(r, "pr"),
    })
}

/// ビューに渡す形。repo ごとに 実行中 → 新しい順 で並べ、上限で切る。
/// 上限で押し出された失敗は `olderBad` で別に返す: run の多い repo では失敗が数分で新しい成功に押し出され、
/// 起動パネルに出ず `claude-spawn -D` でも対処済みにできなかった。ビューと要約は `runs` だけを見る
/// repo の並びは直近に run が動いた順 (run の無い repo は末尾、同時刻は `order` の順)
pub fn dashboard(order: &[String], runs: &HashMap<String, Value>, connected: bool, q: &Query) -> Value {
    let mut by_repo: Vec<(String, Vec<&Value>)> = order.iter().map(|r| (r.clone(), Vec::new())).collect();
    for r in runs.values() {
        let repo = field(r, "repo");
        match by_repo.iter_mut().find(|(name, _)| *name == repo) {
            Some((_, list)) => list.push(r),
            None => by_repo.push((repo, vec![r])),
        }
    }
    if let Some(f) = q.repo.map(str::to_lowercase) {
        let exact = |name: &str| { let n = name.to_lowercase(); n == f || n.rsplit('/').next() == Some(f.as_str()) };
        if by_repo.iter().any(|(name, _)| exact(name)) {
            by_repo.retain(|(name, _)| exact(name));
        } else {
            by_repo.retain(|(name, _)| name.to_lowercase().contains(&f));
        }
    }
    if let Some(since) = q.since {
        // 時刻は ISO 8601 の文字列なので文字列で比べる。その時刻以降の run が無い repo は出さない。
        // 時刻の無い run は残す: 拡張の push (events) で新しく現れた run には at が無く (snapshot の行にしか無い)、
        // それはまさに PR を出した直後の CI なので落とすと肝心の run が消える (#62、CI #122 で踏んだ)
        for (_, list) in by_repo.iter_mut() {
            list.retain(|r| { let t = run_time(r); t.is_empty() || t.as_str() >= since });
        }
        by_repo.retain(|(_, list)| !list.is_empty());
    }
    let latest = |list: &Vec<&Value>| list.iter().map(|r| run_time(r)).max().unwrap_or_default();
    by_repo.sort_by_cached_key(|(_, list)| Reverse(latest(list))); // 安定ソート: 同時刻は元の順

    let mut total = 0;
    let repos: Vec<Value> = by_repo
        .into_iter()
        .map(|(repo, mut list)| {
            list.sort_by_cached_key(|r| (state_class(&field(r, "status")) != "run", Reverse(run_time(r))));
            let active = list.iter().filter(|r| state_class(&field(r, "status")) == "run").count();
            let bad = list.iter().filter(|r| state_class(&field(r, "status")) == "bad").count();
            total += list.len();
            let rest = list.split_off(list.len().min(MAX_RUNS_PER_REPO));
            json!({
                "repo": repo, "total": list.len() + rest.len(), "active": active, "bad": bad,
                "runs": list.into_iter().map(run_view).collect::<Vec<_>>(),
                "olderBad": rest.into_iter().filter(|r| state_class(&field(r, "status")) == "bad").map(run_view).collect::<Vec<_>>(),
            })
        })
        .collect();
    json!({ "connected": connected, "totalRuns": total, "repos": repos })
}

/// モデルに見せる要約。実行中の run と、workflow ごとの最新が赤のものだけを並べる
pub fn summary(d: &Value) -> String {
    let repos = d["repos"].as_array().cloned().unwrap_or_default();
    let mut lines = vec![format!(
        "{} repos · {} runs · {}",
        repos.len(),
        d["totalRuns"],
        if d["connected"].as_bool() == Some(true) { "拡張は bridge に接続中" } else { "拡張 (ダッシュボード) が bridge に繋がっていない — 表示は最後に届いた状態" }
    )];
    for r in &repos {
        let mut seen = Vec::new();
        for run in r["runs"].as_array().into_iter().flatten() {
            let wf = field(run, "workflow");
            let first = !seen.contains(&wf);
            seen.push(wf.clone());
            let st = field(run, "state");
            if st == "run" || (st == "bad" && first) {
                lines.push(format!("{} {} #{}: {} [{}] — {}", field(r, "repo"), wf, field(run, "run"), field(run, "status"), field(run, "ref"), field(run, "title")));
            }
        }
    }
    lines.join("\n")
}

fn repo_arg() -> Value {
    json!({
        "type": "object",
        "properties": {
            "repo": { "type": "string", "description": "repo で絞る (例: alc-app か ippoan/alc-app)。完全一致があればそれだけ、無ければ部分一致。省略すると全 repo" },
            "since": { "type": "string", "description": "この時刻以降に始まった run だけ (ISO 8601、UTC の Z 付き。例: 2026-11-12T13:00:00Z)。PR を出した repo をその時刻から見るときに repo と一緒に渡す" }
        },
        "additionalProperties": false
    })
}

fn tool_defs() -> Value {
    json!([
        {
            "name": TOOL,
            "title": "GitHub Actions ダッシュボード",
            "description": "watch 中の全 repo の GitHub Actions の run (実行中・失敗・経過時間) を、拡張のダッシュボードと同じ見た目のウィジェットで出す。\
結果のテキストは実行中の run と workflow ごとの最新が赤の run だけの要約。\
データはログイン済みのブラウザ (gh-actions-live 拡張) が bridge に流したもので、GitHub の API は叩かない。ウィジェットはホストが許す経路 (ツール呼び出しかリソースの読み出し) で 5 秒ごとに更新する。",
            "inputSchema": repo_arg(),
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
            "_meta": { "ui": { "resourceUri": view_uri() }, "ui/resourceUri": view_uri() }
        },
        {
            "name": DATA_TOOL,
            "title": "GitHub Actions ダッシュボードのデータ (ウィジェット用)",
            "description": "actions_dashboard のウィジェットが更新に使う。repo ごとの run を JSON で返す (大きいのでモデルからは呼ばない)",
            "inputSchema": repo_arg(),
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
            "_meta": { "ui": { "resourceUri": view_uri(), "visibility": ["app"] } }
        }
    ])
}

fn ok(id: &Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn err(id: &Value, code: i64, message: impl Into<String>) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message.into() } })
}

/// JSON-RPC 1 通を処理する。通知 (id 無し) は None。`data` はツールが呼ばれたときだけ評価する
pub fn handle(req: &Value, data: impl FnOnce(&Query) -> Value) -> Option<Value> {
    let id = req.get("id")?.clone();
    let params = &req["params"];
    let res = match req["method"].as_str().unwrap_or("") {
        "initialize" => {
            let asked = params["protocolVersion"].as_str().unwrap_or("");
            let version = if PROTOCOLS.contains(&asked) { asked } else { LATEST_PROTOCOL };
            ok(&id, json!({
                "protocolVersion": version,
                "capabilities": { "tools": {}, "resources": {} },
                "serverInfo": { "name": "gh-actions-live", "version": env!("CARGO_PKG_VERSION") },
                "instructions": "GitHub Actions の run の一覧を見るときは actions_dashboard を呼ぶ (ウィジェットが出る)。CI の完了を待つ見張りは従来どおり ws /watch の Monitor で。"
            }))
        }
        "ping" => ok(&id, json!({})),
        "tools/list" => ok(&id, json!({ "tools": tool_defs() })),
        "tools/call" => {
            let q = Query::from_args(&params["arguments"]);
            match params["name"].as_str() {
                // モデル向け: 要約だけ (structuredContent を付けるとそちらがモデルに渡る)
                // ウィジェットには _meta で同じデータを渡す (_meta はモデルに渡らない)。Claude Code のホストは
                // ウィジェットからの tools/call を受けない ("Method not found") ので、表示はこの結果だけで描く
                Some(TOOL) => {
                    let d = data(&q);
                    ok(&id, json!({ "content": [{ "type": "text", "text": summary(&d) }], "_meta": { META_KEY: d } }))
                }
                Some(DATA_TOOL) => {
                    let d = data(&q);
                    ok(&id, json!({ "content": [{ "type": "text", "text": summary(&d) }], "structuredContent": d }))
                }
                _ => return Some(err(&id, -32602, format!("知らないツール: {}", params["name"]))),
            }
        }
        "resources/list" => ok(&id, json!({ "resources": [{
            "uri": view_uri(), "name": "GitHub Actions dashboard view", "mimeType": MIME,
            "description": "actions_dashboard の結果を repo ごとの列で出すビュー"
        }] })),
        "resources/templates/list" => ok(&id, json!({ "resourceTemplates": [{
            "uriTemplate": format!("{DATA_URI}{{?repo,since}}"), "name": "GitHub Actions dashboard data", "mimeType": "application/json"
        }] })),
        "resources/read" => {
            let uri = params["uri"].as_str().unwrap_or("");
            let (base, query) = uri.split_once('?').unwrap_or((uri, ""));
            // データ: `?` の手前が完全一致のときだけ (前方一致にしない)
            if base == DATA_URI || base == DATA_URI_UI {
                let args: serde_json::Map<String, Value> = form_urlencoded::parse(query.as_bytes())
                    .filter(|(k, _)| k == "repo" || k == "since")
                    .map(|(k, v)| (k.into_owned(), Value::String(v.into_owned())))
                    .collect();
                let args = Value::Object(args);
                let d = data(&Query::from_args(&args));
                return Some(ok(&id, json!({ "contents": [{ "uri": uri, "mimeType": "application/json", "text": d.to_string() }] })));
            }
            if uri != view_uri() {
                return Some(err(&id, -32002, format!("知らないリソース: {}", params["uri"])));
            }
            ok(&id, json!({ "contents": [{
                "uri": view_uri(), "mimeType": MIME, "text": view_html(),
                "_meta": { "ui": { "prefersBorder": true } }
            }] }))
        }
        m => err(&id, -32601, format!("知らない method: {m}")),
    };
    Some(res)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runs() -> HashMap<String, Value> {
        [
            json!({ "repo": "o/a", "workflow": "CI", "run": "1", "status": "completed successfully", "at": "2026-11-12T01:00:00Z" }),
            json!({ "repo": "o/a", "workflow": "CI", "run": "2", "status": "failed", "at": "2026-11-12T02:00:00Z" }),
            json!({ "repo": "o/b", "workflow": "CI", "run": "7", "status": "currently running", "at": "2026-11-12T00:30:00Z" }),
            json!({ "repo": "o/b", "workflow": "Deploy", "run": "3", "status": "completed successfully", "at": "2026-11-12T03:00:00Z" }),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, r)| (i.to_string(), r))
        .collect()
    }

    fn keyed(list: &[Value]) -> HashMap<String, Value> {
        list.iter().map(|r| (run_key(r), r.clone())).collect()
    }

    #[test]
    fn prune_missed_drops_running_runs_pushed_off_the_page() {
        let stuck = json!({ "repo": "o/a", "workflow": "CI", "run": "1", "status": "currently running", "at": "2026-11-21T02:31:21Z" });
        let old_ok = json!({ "repo": "o/a", "workflow": "CI", "run": "0", "status": "completed successfully", "at": "2026-11-20T00:00:00Z" });
        let other = json!({ "repo": "o/b", "workflow": "CI", "run": "5", "status": "queued", "at": "2026-11-01T00:00:00Z" });
        let mut runs = keyed(&[stuck.clone(), old_ok.clone(), other.clone()]);
        let snap = [json!({ "repo": "o/a", "workflow": "CI", "run": "9", "status": "completed successfully", "at": "2026-12-04T00:00:00Z" })];
        runs.extend(keyed(&snap));
        assert_eq!(prune_missed(&mut runs, &snap), vec![run_key(&stuck)]);
        assert!(runs.contains_key(&run_key(&old_ok)), "終わった run は残す");
        assert!(runs.contains_key(&run_key(&other)), "snapshot に無い repo は触らない");
    }

    #[test]
    fn prune_missed_keeps_running_runs_that_may_still_be_on_the_page() {
        // snapshot の一番古い run より新しい / 時刻の無い (push で現れたばかり) 実行中は残す
        let newer = json!({ "repo": "o/a", "workflow": "CI", "run": "3", "status": "in progress", "at": "2026-12-04T01:00:00Z" });
        let no_time = json!({ "repo": "o/a", "workflow": "CI", "run": "4", "status": "queued" });
        let mut runs = keyed(&[newer, no_time]);
        let snap = [json!({ "repo": "o/a", "workflow": "CI", "run": "2", "status": "failed", "at": "2026-12-04T00:00:00Z" })];
        assert!(prune_missed(&mut runs, &snap).is_empty());
        // snapshot に時刻が 1 つも無ければ何もしない (起動直後の空 / 読み込み前の snapshot)
        let mut runs = keyed(&[json!({ "repo": "o/a", "workflow": "CI", "run": "1", "status": "queued", "at": "2026-01-01T00:00:00Z" })]);
        assert!(prune_missed(&mut runs, &[json!({ "repo": "o/a", "workflow": "CI", "run": "2", "status": "queued" })]).is_empty());
        assert!(prune_missed(&mut runs, &[]).is_empty());
    }

    #[test]
    fn classifies_like_the_extension() {
        assert_eq!(state_class("completed successfully"), "ok");
        assert_eq!(state_class("currently running"), "run");
        assert_eq!(state_class("queued"), "run");
        assert_eq!(state_class("failed"), "bad");
        assert_eq!(state_class("cancelled"), "bad");
        assert_eq!(state_class("action required"), "bad");
        assert_eq!(state_class("skipped"), "idle");
    }

    #[test]
    fn repos_by_recent_runs_active_first_and_empty_repos_last() {
        let order = vec!["o/empty".to_string(), "o/a".to_string(), "o/b".to_string()];
        let d = dashboard(&order, &runs(), true, &Query::default());
        let names: Vec<_> = d["repos"].as_array().unwrap().iter().map(|r| field(r, "repo")).collect();
        assert_eq!(names, ["o/b", "o/a", "o/empty"]);
        let b = &d["repos"][0];
        assert_eq!(field(&b["runs"][0], "run"), "7"); // 実行中が古くても上
        assert_eq!((b["active"].as_u64(), b["bad"].as_u64()), (Some(1), Some(0)));
        assert_eq!(field(&d["repos"][1]["runs"][0], "run"), "2"); // 新しい順
        assert_eq!(d["totalRuns"], 4);
    }

    #[test]
    fn passes_pr_number_through() {
        let mut rs = HashMap::new();
        rs.insert("a".into(), json!({ "repo": "o/a", "workflow": "CI", "run": "2", "status": "failed", "at": "2026-11-12T01:00:00Z", "pr": "892" }));
        rs.insert("b".into(), json!({ "repo": "o/a", "workflow": "CI", "run": "1", "status": "failed", "at": "2026-11-12T00:00:00Z" }));
        let d = dashboard(&[], &rs, true, &Query::default());
        assert_eq!(field(&d["repos"][0]["runs"][0], "pr"), "892");
        assert_eq!(d["repos"][0]["runs"][1]["pr"], ""); // 古い拡張 / 分からない run は空
    }

    #[test]
    fn caps_runs_per_repo_and_filters_by_repo() {
        let many: HashMap<String, Value> = (0..20)
            .map(|i| (i.to_string(), json!({ "repo": "o/a", "workflow": "CI", "run": i.to_string(), "status": "completed successfully", "at": format!("2026-11-12T00:{i:02}:00Z") })))
            .collect();
        let d = dashboard(&[], &many, true, &Query::default());
        assert_eq!(d["repos"][0]["runs"].as_array().unwrap().len(), MAX_RUNS_PER_REPO);
        assert_eq!(d["repos"][0]["total"], 20);
        assert_eq!(dashboard(&[], &runs(), true, &Query { repo: Some("B"), since: None })["repos"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn failures_pushed_off_the_cap_go_to_older_bad() {
        // 一番古い 0 と 1 が失敗、残りは成功。19 も失敗だが上限の内側なので runs にだけ出る
        let many: HashMap<String, Value> = (0..20)
            .map(|i| (i.to_string(), json!({ "repo": "o/a", "workflow": "CI", "run": i.to_string(), "status": if i < 2 || i == 19 { "failed" } else { "completed successfully" }, "href": format!("h{i}"), "at": format!("2026-11-12T00:{i:02}:00Z") })))
            .collect();
        let d = dashboard(&[], &many, true, &Query::default());
        let r = &d["repos"][0];
        let nums = |k: &str| r[k].as_array().unwrap().iter().map(|x| field(x, "run")).collect::<Vec<_>>();
        assert_eq!(nums("olderBad"), ["1", "0"]);
        assert_eq!(nums("runs").len(), MAX_RUNS_PER_REPO);
        assert_eq!((&r["total"], &r["bad"], &r["olderBad"][0]["href"]), (&json!(20), &json!(3), &json!("h1")));
        // 要約は runs だけを見る (後の成功が見えないので、古い失敗を「最新が赤」と言わない)
        let s = summary(&d);
        assert!(s.contains("CI #19: failed") && !s.contains("CI #1:") && !s.contains("CI #0:"), "{s}");
    }

    #[test]
    fn repo_prefers_exact_match_and_since_drops_older_runs() {
        let mut rs = runs();
        rs.insert("x".into(), json!({ "repo": "o/a-s3", "workflow": "CI", "run": "1", "status": "failed", "at": "2026-11-12T05:00:00Z" }));
        let names = |d: &Value| d["repos"].as_array().unwrap().iter().map(|r| field(r, "repo")).collect::<Vec<_>>();
        // "a" は o/a に完全一致 (owner を省いた名前) するので o/a-s3 は出さない
        assert_eq!(names(&dashboard(&[], &rs, true, &Query { repo: Some("a"), since: None })), ["o/a"]);
        // 完全一致が無ければ部分一致
        assert_eq!(names(&dashboard(&[], &rs, true, &Query { repo: Some("a-s"), since: None })), ["o/a-s3"]);
        // since 以降の run だけ。残らない repo は出さない
        let d = dashboard(&[], &rs, true, &Query { repo: None, since: Some("2026-11-12T02:00:00Z") });
        assert_eq!(names(&d), ["o/a-s3", "o/b", "o/a"]);
        assert_eq!(d["repos"][2]["runs"].as_array().unwrap().len(), 1, "o/a は 02:00 の run だけ");
        // 時刻の無い run (push で新しく現れたもの) は since で絞っても残す
        rs.insert("y".into(), json!({ "repo": "o/c", "workflow": "CI", "run": "9", "status": "queued" }));
        let d = dashboard(&[], &rs, true, &Query { repo: Some("c"), since: Some("2026-11-12T23:00:00Z") });
        assert_eq!(names(&d), ["o/c"]);
        let d = dashboard(&[], &rs, true, &Query { repo: Some("ippoan/none"), since: None });
        assert!(d["repos"].as_array().unwrap().is_empty());
    }

    #[test]
    fn summary_lists_running_and_latest_failures_only() {
        let s = summary(&dashboard(&[], &runs(), false, &Query::default()));
        assert!(s.contains("o/b CI #7: currently running"), "{s}");
        assert!(s.contains("o/a CI #2: failed"), "{s}");
        assert!(!s.contains("#1:") && !s.contains("#3:"), "{s}");
        assert!(s.contains("繋がっていない"));
    }

    #[test]
    fn jsonrpc_flow() {
        let call = |m: &str, p: Value| handle(&json!({ "jsonrpc": "2.0", "id": 1, "method": m, "params": p }), |_: &Query| json!({ "repos": [], "totalRuns": 0, "connected": true })).unwrap();
        assert_eq!(call("initialize", json!({ "protocolVersion": "2025-03-26" }))["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(call("initialize", json!({ "protocolVersion": "1999-01-01" }))["result"]["protocolVersion"], LATEST_PROTOCOL);
        let tools = call("tools/list", json!({}));
        assert_eq!(tools["result"]["tools"][0]["_meta"]["ui"]["resourceUri"], view_uri());
        assert!(view_uri().starts_with("ui://gh-actions-live/dashboard-") && view_uri().ends_with(".html"));
        assert_eq!(tools["result"]["tools"][1]["_meta"]["ui"]["visibility"], json!(["app"]));
        let model = call("tools/call", json!({ "name": TOOL, "arguments": {} }));
        assert!(model["result"].get("structuredContent").is_none(), "モデル向けに JSON を渡さない");
        assert!(model["result"]["_meta"][META_KEY]["repos"].is_array(), "ウィジェットには _meta で渡す");
        assert!(model["result"]["content"][0]["text"].as_str().unwrap().contains("repos"));
        assert!(call("tools/call", json!({ "name": DATA_TOOL, "arguments": {} }))["result"]["structuredContent"].is_object());
        assert_eq!(call("tools/call", json!({ "name": "nope" }))["error"]["code"], -32602);
        let html = call("resources/read", json!({ "uri": view_uri() }));
        let text = html["result"]["contents"][0]["text"].as_str().unwrap();
        assert!(text.contains("ui/initialize") && !text.contains("https://cdn."), "外から何も読まない");
        assert!(text.contains(&view_version()) && !text.contains("__WIDGET_VERSION__"), "見出しに版を出す");
        assert_eq!(call("bogus", json!({}))["error"]["code"], -32601);
        assert!(handle(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }), |_: &Query| Value::Null).is_none());
    }

    #[test]
    fn resources_read_serves_dashboard_data() {
        let rs = runs();
        let read = |uri: &str| handle(&json!({ "jsonrpc": "2.0", "id": 1, "method": "resources/read", "params": { "uri": uri } }), |q: &Query| dashboard(&[], &rs, true, q)).unwrap();
        let repos = |res: &Value| -> Vec<String> {
            let d: Value = serde_json::from_str(res["result"]["contents"][0]["text"].as_str().unwrap()).unwrap();
            d["repos"].as_array().unwrap().iter().map(|r| field(r, "repo")).collect()
        };
        let all = read(DATA_URI);
        assert_eq!(all["result"]["contents"][0]["mimeType"], "application/json");
        assert_eq!(all["result"]["contents"][0]["uri"], DATA_URI);
        assert_eq!(repos(&all).len(), 2);
        let b = read("ui://gh-actions-live/data?repo=b");
        assert_eq!(b["result"]["contents"][0]["uri"], "ui://gh-actions-live/data?repo=b", "要求どおりの uri を返す");
        assert_eq!(repos(&b), ["o/b"]);
        // %3A が decode されて since で絞れる (o/a の 01:00 と o/b の 00:30 が落ちる)
        let since = read("gh-actions-live://dashboard?since=2026-11-12T02%3A00%3A00Z");
        let d: Value = serde_json::from_str(since["result"]["contents"][0]["text"].as_str().unwrap()).unwrap();
        let runs_left: Vec<String> = d["repos"].as_array().unwrap().iter().flat_map(|r| r["runs"].as_array().unwrap().iter().map(|x| field(x, "run"))).collect();
        assert_eq!(runs_left.len(), 2, "{runs_left:?}");
        assert!(!runs_left.contains(&"1".to_string()) && !runs_left.contains(&"7".to_string()));
        assert_eq!(read("gh-actions-live://dashboardX")["error"]["code"], -32002, "前方一致にしない");
        assert_eq!(read("gh-actions-live://dashboardX?repo=b")["error"]["code"], -32002);
    }

    #[test]
    fn resource_templates_list_has_data_template() {
        let res = handle(&json!({ "jsonrpc": "2.0", "id": 1, "method": "resources/templates/list" }), |_: &Query| Value::Null).unwrap();
        let t = res["result"]["resourceTemplates"].as_array().unwrap();
        assert_eq!(t.len(), 1);
        assert_eq!(t[0]["uriTemplate"], "gh-actions-live://dashboard{?repo,since}");
        assert_eq!(t[0]["mimeType"], "application/json");
    }

    fn obj(v: Value) -> serde_json::Map<String, Value> {
        v.as_object().cloned().unwrap()
    }

    #[test]
    fn fill_seen_at_sets_t_when_run_has_no_time() {
        let mut run = obj(json!({ "repo": "o/a", "run": "1" }));
        fill_seen_at(&mut run, &obj(json!({ "t": "2026-11-12T05:00:00Z" })));
        assert_eq!(run["seenAt"], "2026-11-12T05:00:00Z");
        // 空文字の at は無いのと同じ
        let mut run = obj(json!({ "at": "" }));
        fill_seen_at(&mut run, &obj(json!({ "t": "2026-11-12T05:00:00Z" })));
        assert_eq!(run["seenAt"], "2026-11-12T05:00:00Z");
    }

    #[test]
    fn fill_seen_at_keeps_existing_time() {
        let mut run = obj(json!({ "at": "2026-11-12T01:00:00Z" }));
        fill_seen_at(&mut run, &obj(json!({ "t": "2026-11-12T05:00:00Z" })));
        assert!(run.get("seenAt").is_none(), "at があれば seenAt を作らない");
        let mut run = obj(json!({ "seenAt": "2026-11-12T02:00:00Z" }));
        fill_seen_at(&mut run, &obj(json!({ "t": "2026-11-12T05:00:00Z" })));
        assert_eq!(run["seenAt"], "2026-11-12T02:00:00Z", "最初に見た時刻を後の event で上書きしない");
    }

    #[test]
    fn fill_seen_at_ignores_events_without_t() {
        for ev in [json!({}), json!({ "t": "" }), json!({ "t": 1 })] {
            let mut run = obj(json!({ "run": "1" }));
            fill_seen_at(&mut run, &obj(ev));
            assert!(run.get("seenAt").is_none());
        }
    }

    #[test]
    fn dashboard_gives_seen_at_as_at() {
        let runs: HashMap<String, Value> =
            [("k".to_string(), json!({ "repo": "o/a", "run": "1", "status": "currently running", "seenAt": "2026-11-12T05:00:00Z" }))].into();
        let d = dashboard(&[], &runs, true, &Query::default());
        assert_eq!(d["repos"][0]["runs"][0]["at"], "2026-11-12T05:00:00Z");
    }
}
